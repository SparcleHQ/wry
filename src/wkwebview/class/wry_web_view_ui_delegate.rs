// Copyright 2020-2024 Tauri Programme within The Commons Conservancy
// SPDX-License-Identifier: Apache-2.0
// SPDX-License-Identifier: MIT

#[cfg(target_os = "macos")]
use std::{cell::RefCell, ptr::null_mut, rc::Rc};

use block2::Block;
#[cfg(target_os = "macos")]
use objc2::DefinedClass;
use objc2::{define_class, msg_send, rc::Retained, runtime::NSObject, ClassType, MainThreadOnly};
#[cfg(target_os = "macos")]
use objc2_app_kit::{NSModalResponse, NSModalResponseOK, NSOpenPanel, NSWindowDelegate};
use objc2_foundation::{MainThreadMarker, NSObjectProtocol};

/// The one cached `NSOpenPanel`, hoisted to module scope so it can be warmed
/// BEFORE WebKit ever asks for it. Main-thread only, hence `thread_local!`.
#[cfg(target_os = "macos")]
thread_local! {
  static CACHED_PANEL: RefCell<Option<Retained<NSOpenPanel>>> = RefCell::new(None);
}

/// Construct the file panel now, while the vendor is known good.
///
/// WHY THIS EXISTS. `run_file_upload_panel` is called by WebKit SYNCHRONOUSLY on
/// the main thread, and it must call the completion handler exactly once or the
/// page's `<input type="file">` stays pending. Every path in there answers the
/// handler — except one: `+[NSOpenPanel openPanel]` itself can never return.
/// It is vended by `com.apple.appkit.xpc.openAndSavePanelService`, and when that
/// service does not answer, construction parks in `-[NSSavePanel init]` forever.
/// No return means no handler call, and that single unanswered request disables
/// file inputs for the WHOLE web process.
///
/// Measured on a shipped app, 2026-08-29: after such a wedge the main thread
/// recovers and the vendor process is GONE, but the picker stays dead — a full
/// document reload does not clear it, because the pending request lives above the
/// document. Restarting the app is the only remedy. So the wedge must be
/// PREVENTED; it cannot be recovered from.
///
/// The construct-once cache below removes every construction after the first.
/// This lets a host warm that first one at a moment of its choosing — during
/// webview setup, before any WebKit request exists — so that if it ever does
/// hang, it hangs with NOTHING outstanding, and a restart genuinely fixes it
/// instead of leaving a silently crippled process.
///
/// Idempotent, cheap after the first call, and safe to call on every webview.
#[cfg(target_os = "macos")]
pub fn prewarm_file_panel(_mtm: MainThreadMarker) {
  CACHED_PANEL.with(|c| {
    if c.borrow().is_some() {
      return;
    }
    // Same nil tolerance as the request path: AppKit really can hand back nil
    // when the vendor is unavailable, and objc2 would panic on a non-null
    // binding. A failed warm is not fatal — the request path will simply try
    // again later, exactly as it does today.
    let fresh: Option<Retained<NSOpenPanel>> =
      unsafe { msg_send![NSOpenPanel::class(), openPanel] };
    if let Some(fresh) = fresh {
      *c.borrow_mut() = Some(fresh);
    }
  });
}
#[cfg(target_os = "macos")]
use objc2_foundation::{NSArray, NSURL};

#[cfg(target_os = "macos")]
use objc2_web_kit::WKOpenPanelParameters;
use objc2_web_kit::{
  WKFrameInfo, WKMediaCaptureType, WKPermissionDecision, WKSecurityOrigin, WKUIDelegate,
};

use crate::{NewWindowFeatures, NewWindowResponse, WryWebView};

#[cfg(target_os = "macos")]
struct NewWindow {
  #[allow(dead_code)]
  ns_window: Retained<objc2_app_kit::NSWindow>,
  #[allow(dead_code)]
  webview: Retained<objc2_web_kit::WKWebView>,
  #[allow(dead_code)]
  delegate: Retained<WryNSWindowDelegate>,
}

// SAFETY: we are not using the new window at all, just dropping it on another thread
#[cfg(target_os = "macos")]
unsafe impl Send for NewWindow {}

#[cfg(target_os = "macos")]
impl Drop for NewWindow {
  fn drop(&mut self) {
    unsafe {
      self.webview.removeFromSuperview();
    }
  }
}

#[cfg(target_os = "macos")]
struct WryNSWindowDelegateIvars {
  on_close: Box<dyn Fn()>,
}

#[cfg(target_os = "macos")]
define_class!(
  #[unsafe(super(NSObject))]
  #[thread_kind = MainThreadOnly]
  #[ivars = WryNSWindowDelegateIvars]
  struct WryNSWindowDelegate;

  unsafe impl NSObjectProtocol for WryNSWindowDelegate {}

  unsafe impl NSWindowDelegate for WryNSWindowDelegate {
    #[unsafe(method(windowWillClose:))]
    unsafe fn will_close(&self, _notification: &objc2_foundation::NSNotification) {
      let on_close = &self.ivars().on_close;
      on_close();
    }
  }
);

#[cfg(target_os = "macos")]
impl WryNSWindowDelegate {
  pub fn new(mtm: MainThreadMarker, on_close: Box<dyn Fn()>) -> Retained<Self> {
    let delegate = mtm
      .alloc::<WryNSWindowDelegate>()
      .set_ivars(WryNSWindowDelegateIvars { on_close });
    unsafe { msg_send![super(delegate), init] }
  }
}

pub struct WryWebViewUIDelegateIvars {
  #[cfg(target_os = "macos")]
  new_window_req_handler: Option<Box<dyn Fn(String, NewWindowFeatures) -> NewWindowResponse>>,
  #[cfg(target_os = "macos")]
  new_windows: Rc<RefCell<Vec<NewWindow>>>,
}

define_class!(
  #[unsafe(super(NSObject))]
  #[thread_kind = MainThreadOnly]
  #[ivars = WryWebViewUIDelegateIvars]
  pub struct WryWebViewUIDelegate;

  unsafe impl NSObjectProtocol for WryWebViewUIDelegate {}

  unsafe impl WKUIDelegate for WryWebViewUIDelegate {
    #[cfg(target_os = "macos")]
    #[unsafe(method(webView:runOpenPanelWithParameters:initiatedByFrame:completionHandler:))]
    fn run_file_upload_panel(
      &self,
      _webview: &WryWebView,
      open_panel_params: &WKOpenPanelParameters,
      _frame: &WKFrameInfo,
      handler: &block2::Block<dyn Fn(*const NSArray<NSURL>)>,
    ) {
      unsafe {
        // The completion handler is NOT optional: WebKit holds the file input in a
        // pending state until it is called exactly once. Every early return below
        // therefore reports "no files chosen" rather than simply returning, which
        // would leave the page's <input type="file"> wedged for the tab's lifetime.
        let Some(_mtm) = MainThreadMarker::new() else {
          (*handler).call((null_mut(),));
          return;
        };
        // `NSOpenPanel::openPanel` is bound as returning a non-null Retained, so a
        // nil return makes objc2 panic — and a panic here unwinds into WebKit's
        // Objective-C frames, which aborts the whole application. AppKit really can
        // hand back nil (the panel is vended by com.apple.appkit.xpc.
        // openAndSavePanelService, so a broken or unavailable connection to that
        // service surfaces exactly this way, and it is observed on long-running
        // processes). A file input on any web page must never be able to take the
        // host app down, so ask for an Option and treat nil as a cancelled picker:
        // the user sees the upload do nothing instead of losing the app.
        //
        // CONSTRUCT ONCE, REUSE FOREVER. The nil guard above covers a vendor that
        // ANSWERS with nothing. It does not cover a vendor that does not answer at
        // all — and that is the failure actually observed in the field (Bolt
        // 0.1.159, 2026-08-26): `+[NSOpenPanel openPanel]` parks in
        // `-[NSSavePanel _initBridgeAndStuff]` → `-[HIRunLoopSemaphore wait:]`
        // forever, 1407 of 1526 samples at 0% CPU, and every later file input in
        // that process hangs the same way. Guarding the nil RETURN turned a rare
        // abort into a permanent beachball; it did not remove the dependency.
        //
        // The wedge is in CONSTRUCTION, so stop constructing per click. An
        // NSOpenPanel is reusable — every per-invocation setting is applied below,
        // after the cache is consulted — so one panel obtained while the vendor is
        // healthy serves the rest of the process. This delegate is MainThreadOnly
        // and NSOpenPanel is main-thread-only, so a thread-local is the right
        // lifetime and needs no lock.
        //
        // HONEST LIMIT: this cannot save a process whose vendor is ALREADY bad
        // before the first picker is ever opened — the first construction is still
        // a construction. It removes every construction after that, which is the
        // observed shape (a process that worked for hours and then stopped). A
        // host app that wants full cover should warm this early, while the vendor
        // is known good.
        // CACHED_PANEL now lives at module scope so `prewarm_file_panel` can fill
        // it before WebKit ever asks. Behaviour here is unchanged: warm hit, or
        // construct once and cache.
        let cached = CACHED_PANEL.with(|c| c.borrow().clone());
        let open_panel = match cached {
          Some(panel) => panel,
          None => {
            let fresh: Option<Retained<NSOpenPanel>> =
              msg_send![NSOpenPanel::class(), openPanel];
            let Some(fresh) = fresh else {
              (*handler).call((null_mut(),));
              return;
            };
            CACHED_PANEL.with(|c| *c.borrow_mut() = Some(fresh.clone()));
            fresh
          }
        };
        open_panel.setCanChooseFiles(true);
        let allow_multi = open_panel_params.allowsMultipleSelection();
        open_panel.setAllowsMultipleSelection(allow_multi);
        let allow_dir = open_panel_params.allowsDirectories();
        open_panel.setCanChooseDirectories(allow_dir);
        let ok: NSModalResponse = open_panel.runModal();
        if ok == NSModalResponseOK {
          let url = open_panel.URLs();
          (*handler).call((Retained::as_ptr(&url),));
        } else {
          (*handler).call((null_mut(),));
        }
      }
    }

    #[unsafe(method(webView:requestMediaCapturePermissionForOrigin:initiatedByFrame:type:decisionHandler:))]
    fn request_media_capture_permission(
      &self,
      _webview: &WryWebView,
      _origin: &WKSecurityOrigin,
      _frame: &WKFrameInfo,
      _capture_type: WKMediaCaptureType,
      decision_handler: &Block<dyn Fn(WKPermissionDecision)>,
    ) {
      //https://developer.apple.com/documentation/webkit/wkpermissiondecision?language=objc
      (*decision_handler).call((WKPermissionDecision::Grant,));
    }

    #[cfg(target_os = "macos")]
    #[unsafe(method_id(webView:createWebViewWithConfiguration:forNavigationAction:windowFeatures:))]
    unsafe fn create_web_view_for_navigation_action(
      &self,
      webview: &WryWebView,
      configuration: &objc2_web_kit::WKWebViewConfiguration,
      action: &objc2_web_kit::WKNavigationAction,
      window_features: &objc2_web_kit::WKWindowFeatures,
    ) -> Option<Retained<objc2_web_kit::WKWebView>> {
      if let Some(new_window_req_handler) = &self.ivars().new_window_req_handler {
        let request = action.request();
        let url = request.URL().unwrap().absoluteString().unwrap();

        let current_window = webview.window().unwrap();
        let screen = current_window.screen().unwrap();
        let screen_frame = screen.frame();

        match new_window_req_handler(
          url.to_string(),
          NewWindowFeatures {
            size: if let (Some(width), Some(height)) =
              (window_features.width(), window_features.height())
            {
              Some(dpi::LogicalSize::new(
                width.doubleValue(),
                height.doubleValue(),
              ))
            } else {
              None
            },
            position: if let (Some(x), Some(y)) = (window_features.x(), window_features.y()) {
              Some(dpi::LogicalPosition::new(x.doubleValue(), y.doubleValue()))
            } else {
              None
            },
            opener: crate::NewWindowOpener {
              webview: webview.into(),
              target_configuration: configuration.into(),
            },
          },
        ) {
          NewWindowResponse::Allow => {
            let mtm = MainThreadMarker::new().unwrap();

            let defaults = current_window.frame();
            let size = objc2_foundation::NSSize::new(
              window_features
                .width()
                .map_or(defaults.size.width, |width| width.doubleValue()),
              window_features
                .height()
                .map_or(defaults.size.height, |height| height.doubleValue()),
            );
            let position = objc2_foundation::NSPoint::new(
              window_features
                .x()
                .map_or(defaults.origin.x, |x| x.doubleValue()),
              window_features.y().map_or(defaults.origin.y, |y| {
                screen_frame.size.height - y.doubleValue() - size.height
              }),
            );
            let rect = objc2_foundation::NSRect::new(position, size);

            let mut flags = objc2_app_kit::NSWindowStyleMask::Titled
              | objc2_app_kit::NSWindowStyleMask::Closable
              | objc2_app_kit::NSWindowStyleMask::Miniaturizable;
            let resizable = window_features
              .allowsResizing()
              .map_or(true, |resizable| resizable.boolValue());
            if resizable {
              flags |= objc2_app_kit::NSWindowStyleMask::Resizable;
            }

            let window = objc2_app_kit::NSWindow::initWithContentRect_styleMask_backing_defer(
              mtm.alloc::<objc2_app_kit::NSWindow>(),
              rect,
              flags,
              objc2_app_kit::NSBackingStoreType::Buffered,
              false,
            );

            // SAFETY: Disable auto-release when closing windows.
            // This is required when creating `NSWindow` outside a window
            // controller.
            window.setReleasedWhenClosed(false);

            let webview = objc2_web_kit::WKWebView::initWithFrame_configuration(
              mtm.alloc::<objc2_web_kit::WKWebView>(),
              window.frame(),
              configuration,
            );

            let new_windows = self.ivars().new_windows.clone();
            let window_id = Retained::as_ptr(&window) as usize;
            let delegate = WryNSWindowDelegate::new(
              mtm,
              Box::new(move || {
                new_windows
                  .borrow_mut()
                  .retain(|window| Retained::as_ptr(&window.ns_window) as usize != window_id);
              }),
            );
            window.setDelegate(Some(objc2::runtime::ProtocolObject::from_ref(&*delegate)));

            window.setContentView(Some(&webview));
            window.makeKeyAndOrderFront(None);

            self.ivars().new_windows.borrow_mut().push(NewWindow {
              ns_window: window,
              webview: webview.clone(),
              delegate,
            });

            Some(webview)
          }
          NewWindowResponse::Create { webview } => Some(webview),
          NewWindowResponse::Deny => None,
        }
      } else {
        None
      }
    }
  }
);

impl WryWebViewUIDelegate {
  pub fn new(
    mtm: MainThreadMarker,
    new_window_req_handler: Option<Box<dyn Fn(String, NewWindowFeatures) -> NewWindowResponse>>,
  ) -> Retained<Self> {
    #[cfg(target_os = "ios")]
    let _new_window_req_handler = new_window_req_handler;

    let delegate = mtm
      .alloc::<WryWebViewUIDelegate>()
      .set_ivars(WryWebViewUIDelegateIvars {
        #[cfg(target_os = "macos")]
        new_window_req_handler,
        #[cfg(target_os = "macos")]
        new_windows: Rc::new(RefCell::new(vec![])),
      });
    unsafe { msg_send![super(delegate), init] }
  }
}
