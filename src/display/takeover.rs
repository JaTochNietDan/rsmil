//! macOS borderless takeover without the native Space transition. A native
//! fullscreen Space can reserve a menu strip even for an undecorated window.
use objc2::{MainThreadMarker, rc::Retained};
use objc2_app_kit::{NSApplication, NSApplicationPresentationOptions as Options, NSView, NSWindow};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

pub struct Takeover {
    window: Retained<NSWindow>,
    app: Retained<NSApplication>,
    original: Options,
    focus_requested: bool,
}

impl Takeover {
    pub fn start(host: &impl HasWindowHandle) -> Option<Self> {
        let main = MainThreadMarker::new()?;
        let handle = host.window_handle().ok()?;
        let RawWindowHandle::AppKit(raw) = handle.as_raw() else {
            return None;
        };
        // SAFETY: AppKit provides a live NSView for the borrowed window handle.
        // The main-thread marker ensures we only access it on the UI thread.
        let view = unsafe { raw.ns_view.cast::<NSView>().as_ref() };
        let window = view.window()?;
        let screen = window.screen()?;
        let app = NSApplication::sharedApplication(main);
        let original = app.presentationOptions();
        app.setPresentationOptions(Options::HideDock | Options::HideMenuBar);
        // A background launch can leave the compositor partway through
        // its opening zoom even when AppKit reports the full screen frame.
        window.setAnimationBehavior(objc2_app_kit::NSWindowAnimationBehavior::None);
        window.setMovable(false);
        window.setFrame_display(screen.frame(), true);
        Some(Self {
            window,
            app,
            original,
            focus_requested: false,
        })
    }

    pub fn update(&mut self, ctx: &eframe::egui::Context) {
        // Ask once after eframe shows the first frame. Respect subsequent
        // user-initiated application switches.
        if !self.focus_requested {
            if self.window.isVisible() {
                self.focus_requested = true;
                ctx.send_viewport_cmd(eframe::egui::ViewportCommand::Focus);
            } else {
                ctx.request_repaint_after(std::time::Duration::from_millis(100));
            }
        }
        if let Some(screen) = self.window.screen() {
            let target = screen.frame();
            if self.window.frame() != target {
                self.window.setFrame_display(target, true);
            }
        }
    }
}

impl Drop for Takeover {
    fn drop(&mut self) {
        self.app.setPresentationOptions(self.original);
    }
}
