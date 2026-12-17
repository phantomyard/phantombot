//! Native notifications for the PWA's `Notification` shim on macOS.
//!
//! WKWebView has no Web Notifications API, so api.js gives the page one and
//! routes it here. UNUserNotificationCenter (not the plugin's deprecated
//! NSUserNotification path) because the PWA needs the whole lifecycle, not
//! just a banner:
//! - every notification is posted under the page's id, so `close()` can
//!   remove exactly that one from Notification Center;
//! - a click and a user dismissal come back through the delegate as
//!   `click` / `close` for that id (dismissal needs the CustomDismissAction
//!   category);
//! - alerts are shown while the app is frontmost, as they were on Electron.
//!
//! Tauri-free on purpose: the shell passes in what to do with a response.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{Bool, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{define_class, msg_send, AllocAnyThread};
use objc2_foundation::{NSArray, NSBundle, NSError, NSSet, NSString};
use objc2_user_notifications::{
    UNAuthorizationOptions, UNMutableNotificationContent, UNNotification, UNNotificationCategory,
    UNNotificationCategoryOptions, UNNotificationDismissActionIdentifier,
    UNNotificationPresentationOptions, UNNotificationRequest, UNNotificationResponse,
    UNNotificationSound, UNUserNotificationCenter, UNUserNotificationCenterDelegate,
};

/// What the user did with a notification: `(id, "click" | "close")`.
type OnResponse = Box<dyn Fn(String, &'static str) + Send + Sync>;
/// A one-shot completion shared by the two Objective-C blocks.
type Done = std::sync::Arc<Mutex<Option<Box<dyn FnOnce(bool) + Send>>>>;

static ON_RESPONSE: OnceLock<OnResponse> = OnceLock::new();
static READY: AtomicBool = AtomicBool::new(false);
const CATEGORY: &str = "ai.phantomyard.notification";

define_class!(
    // SAFETY: NSObject has no subclassing requirements and the class has no
    // Drop impl.
    #[unsafe(super(NSObject))]
    #[name = "PhantomyardNotificationDelegate"]
    struct Delegate;

    unsafe impl NSObjectProtocol for Delegate {}

    unsafe impl UNUserNotificationCenterDelegate for Delegate {
        /// Show alerts even while the app is frontmost (Electron did).
        #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
        fn will_present(
            &self,
            _center: &UNUserNotificationCenter,
            _notification: &UNNotification,
            handler: &block2::DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
        ) {
            handler.call((UNNotificationPresentationOptions::Banner
                | UNNotificationPresentationOptions::List
                | UNNotificationPresentationOptions::Sound,));
        }

        #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
        fn did_receive(
            &self,
            _center: &UNUserNotificationCenter,
            response: &UNNotificationResponse,
            handler: &block2::DynBlock<dyn Fn()>,
        ) {
            let id = response.notification().request().identifier().to_string();
            // SAFETY: a framework-provided constant string.
            let dismissed = response
                .actionIdentifier()
                .isEqualToString(unsafe { UNNotificationDismissActionIdentifier });
            if let Some(on_response) = ON_RESPONSE.get() {
                on_response(id, if dismissed { "close" } else { "click" });
            }
            handler.call(());
        }
    }
);

impl Delegate {
    fn new() -> Retained<Self> {
        let this = Self::alloc().set_ivars(());
        // SAFETY: NSObject's designated initialiser.
        unsafe { msg_send![super(this), init] }
    }
}

/// Install the delegate and category. Returns false (and native
/// notifications stay off) when the process is not a bundled app: the
/// notification center raises without a bundle identifier, as in `cargo run`.
pub fn init(on_response: impl Fn(String, &'static str) + Send + Sync + 'static) -> bool {
    if NSBundle::mainBundle().bundleIdentifier().is_none() {
        return false;
    }
    let _ = ON_RESPONSE.set(Box::new(on_response));
    let center = UNUserNotificationCenter::currentNotificationCenter();
    let delegate = Delegate::new();
    center.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    // The center holds its delegate weakly; it lives as long as the app.
    std::mem::forget(delegate);
    let category = UNNotificationCategory::categoryWithIdentifier_actions_intentIdentifiers_options(
        &NSString::from_str(CATEGORY),
        &NSArray::new(),
        &NSArray::new(),
        UNNotificationCategoryOptions::CustomDismissAction,
    );
    center.setNotificationCategories(&NSSet::from_retained_slice(&[category]));
    READY.store(true, Ordering::SeqCst);
    true
}

/// Post one notification under `id`. `done(true)` once macOS has accepted
/// it; `done(false)` if notifications are off for the app or posting failed.
pub fn show(
    id: &str,
    title: &str,
    body: &str,
    silent: bool,
    done: impl FnOnce(bool) + Send + 'static,
) {
    if !READY.load(Ordering::SeqCst) {
        done(false);
        return;
    }
    let content = UNMutableNotificationContent::new();
    content.setTitle(&NSString::from_str(title));
    content.setBody(&NSString::from_str(body));
    content.setCategoryIdentifier(&NSString::from_str(CATEGORY));
    if !silent {
        content.setSound(Some(&UNNotificationSound::defaultSound()));
    }
    let request = UNNotificationRequest::requestWithIdentifier_content_trigger(
        &NSString::from_str(id),
        &content,
        None,
    );
    // Blocks are Fn, so the one-shot completion sits behind a take().
    let done: Done = std::sync::Arc::new(Mutex::new(Some(Box::new(done))));
    let finish = move |ok: bool| {
        if let Some(done) = done.lock().unwrap().take() {
            done(ok);
        }
    };
    let authorised = RcBlock::new(move |granted: Bool, _error: *mut NSError| {
        if !granted.as_bool() {
            finish(false);
            return;
        }
        let finish = finish.clone();
        let added = RcBlock::new(move |error: *mut NSError| finish(error.is_null()));
        UNUserNotificationCenter::currentNotificationCenter()
            .addNotificationRequest_withCompletionHandler(&request, Some(&added));
    });
    // Asks the OS once; afterwards it answers from the stored setting.
    UNUserNotificationCenter::currentNotificationCenter()
        .requestAuthorizationWithOptions_completionHandler(
            UNAuthorizationOptions::Alert | UNAuthorizationOptions::Sound,
            &authorised,
        );
}

/// Remove one notification, shown or still pending, from Notification Center.
pub fn close(id: &str) {
    if !READY.load(Ordering::SeqCst) {
        return;
    }
    let ids = NSArray::from_retained_slice(&[NSString::from_str(id)]);
    let center = UNUserNotificationCenter::currentNotificationCenter();
    center.removePendingNotificationRequestsWithIdentifiers(&ids);
    center.removeDeliveredNotificationsWithIdentifiers(&ids);
}
