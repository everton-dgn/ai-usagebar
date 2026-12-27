//! AppKit layout and hit-testing need the process's main thread.
//! Run with `cargo test --test macos_status_items -- --run-native` in a macOS GUI session.

// Supply only the view's input data, without linking the full app: linking
// it alongside status_items would register the same Objective-C classes twice.
#[cfg(target_os = "macos")]
#[allow(dead_code)]
mod menu_bar {
    #[derive(Clone, Copy)]
    pub enum Level {
        Green,
        Yellow,
        Red,
    }

    #[derive(Clone)]
    pub struct Chip {
        pub id: String,
        pub stale: bool,
        pub sign_in: bool,
        pub level: Option<Level>,
        pub active_account: bool,
        pub mark: Option<&'static str>,
        pub name: String,
        pub value: Option<String>,
    }

    pub fn state_note(_stale: bool, sign_in: bool, _portuguese: bool) -> &'static str {
        if sign_in { " · sign-in expired" } else { "" }
    }
}
#[cfg(target_os = "macos")]
#[allow(dead_code, unused_imports)]
#[path = "../src/tray/center_bar.rs"]
mod center_bar;
#[cfg(target_os = "macos")]
#[allow(dead_code, unused_imports)]
#[path = "../src/tray/menu_space.rs"]
mod native_menu_space;
// Keep placement deterministic and independent of other apps' changing titles
// or Accessibility permission. AppKit geometry/events remain real; the menu
// measurements are injected and never inspect another process's menu bar.
#[cfg(target_os = "macos")]
mod menu_space {
    pub(crate) use super::native_menu_space::{
        MenuEnd, UnreadStatusItems, accessibility_prompt, centered_x, free_span, stable_menu_end,
    };
    use objc2_foundation::MainThreadMarker;
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
        sync::Mutex,
        time::Instant,
    };

    pub struct Fixture<T>(Mutex<T>);
    impl<T: Copy> Fixture<T> {
        const fn new(value: T) -> Self {
            Self(Mutex::new(value))
        }
        pub fn get(&self) -> T {
            *self.0.lock().unwrap()
        }
        pub fn set(&self, value: T) {
            *self.0.lock().unwrap() = value;
        }
    }
    pub static TRUSTED: Fixture<bool> = Fixture::new(true);
    pub static BAR_AVAILABLE: Fixture<bool> = Fixture::new(true);
    pub static MENU_OWNER: Fixture<Option<i32>> = Fixture::new(Some(42));
    pub static MENU_END: Fixture<Option<MenuEnd>> = Fixture::new(None);
    pub static EXTRAS_START: Fixture<Option<f64>> = Fixture::new(None);
    pub static OWN_START: Fixture<Option<f64>> = Fixture::new(None);
    pub static EXTRAS_READABLE: Fixture<bool> = Fixture::new(true);
    /// Whether a probe finds the bar free.
    pub static GAP_CLEAR: Fixture<bool> = Fixture::new(false);
    pub static GAP_TAKEN: Fixture<bool> = Fixture::new(false);
    /// A camera housing in place of the one that the display may have.
    pub static HOUSING: Fixture<Option<(f64, f64)>> = Fixture::new(None);
    /// The strip looks at the state of the bar once per tick, and nowhere else.
    pub static TICKS: Fixture<u64> = Fixture::new(0);
    /// How often that took asking the system whether it shows, and for whom.
    pub static ASKED: Fixture<u64> = Fixture::new(0);
    pub static ASKED_OWNER: Fixture<u64> = Fixture::new(0);
    /// When the last scan began, and for which layout of the bar.
    pub static LAST_SCAN: Fixture<Option<(Instant, u64)>> = Fixture::new(None);
    /// The tick that asked for it, or the one after that.
    pub static LAST_SCAN_TICK: Fixture<u64> = Fixture::new(0);
    pub fn trusted() -> bool {
        TRUSTED.get()
    }
    pub fn camera_housing(screen: &objc2_app_kit::NSScreen) -> Option<(f64, f64)> {
        HOUSING
            .get()
            .or_else(|| super::native_menu_space::camera_housing(screen))
    }
    pub fn bar_available(_: MainThreadMarker) -> bool {
        ASKED.set(ASKED.get() + 1);
        BAR_AVAILABLE.get()
    }
    pub fn menu_owner() -> Option<i32> {
        ASKED_OWNER.set(ASKED_OWNER.get() + 1);
        if let Some(meanwhile) = MEANWHILE.take() {
            meanwhile();
        }
        MENU_OWNER.get()
    }

    #[derive(Default)]
    pub struct BarState(super::native_menu_space::BarState);
    impl BarState {
        pub fn get(&self, ask: impl FnOnce() -> (bool, Option<i32>)) -> (bool, Option<i32>) {
            TICKS.set(TICKS.get() + 1);
            self.0.get(ask)
        }
        pub fn expire(&self) {
            self.0.expire();
        }
    }

    thread_local! {
        static WATCHING: RefCell<Option<Rc<dyn Fn()>>> = const { RefCell::new(None) };
        static MEANWHILE: Cell<Option<fn()>> = const { Cell::new(None) };
    }
    /// Runs `act` once the system has said whether the bar shows, and before it
    /// says for whom.
    pub fn during_the_next_answer(act: fn()) {
        MEANWHILE.set(Some(act));
    }
    pub struct BarWatch;
    impl BarWatch {
        pub fn new(_: MainThreadMarker, changed: impl Fn() + 'static) -> Self {
            WATCHING.set(Some(Rc::new(changed)));
            Self
        }
    }
    impl Drop for BarWatch {
        fn drop(&mut self) {
            WATCHING.take();
        }
    }
    /// The system reports that the state of the bar changed.
    pub fn report_change() {
        let changed = WATCHING.with_borrow(Clone::clone);
        changed.expect("the strip watches the bar")();
    }

    use std::sync::mpsc::{self, Receiver, Sender};
    struct Gate(Mutex<Option<(Sender<()>, Receiver<()>)>>);
    impl Gate {
        fn delay_one(&self) -> (Receiver<()>, Sender<()>) {
            let (started, observed) = mpsc::channel();
            let (release, wait) = mpsc::channel();
            *self.0.lock().unwrap() = Some((started, wait));
            (observed, release)
        }
        fn pass(&self) {
            let next = self.0.lock().unwrap().take();
            if let Some((started, wait)) = next {
                started.send(()).unwrap();
                wait.recv_timeout(std::time::Duration::from_secs(3))
                    .unwrap();
            }
        }
    }
    static NEXT_READ: Gate = Gate(Mutex::new(None));
    static NEXT_PROBE: Gate = Gate(Mutex::new(None));
    pub fn delay_one_read() -> (Receiver<()>, Sender<()>) {
        NEXT_READ.delay_one()
    }
    pub fn delay_one_probe() -> (Receiver<()>, Sender<()>) {
        NEXT_PROBE.delay_one()
    }
    pub fn app_menu_end(_owner: i32, _bar_width: f64) -> Option<MenuEnd> {
        let end = MENU_END.get().filter(|_| trusted());
        NEXT_READ.pass();
        end
    }
    /// When the last probe of the bar began, and where.
    pub static LAST_PROBE: Fixture<Option<(Instant, f64)>> = Fixture::new(None);
    pub fn clear_menu_gap(_owner: i32, right: f64, _height: f64) -> bool {
        LAST_PROBE.set(Some((Instant::now(), right)));
        NEXT_PROBE.pass();
        GAP_CLEAR.get()
    }

    #[derive(Default)]
    pub struct StatusItems {}
    impl StatusItems {
        pub fn start(
            &mut self,
            display_epoch: u64,
            _owner: i32,
            _bar_width: f64,
            _bar_height: f64,
            own_start: Option<f64>,
        ) -> Result<Option<f64>, UnreadStatusItems> {
            LAST_SCAN.set(Some((Instant::now(), display_epoch)));
            LAST_SCAN_TICK.set(TICKS.get());
            OWN_START.set(own_start);
            if GAP_TAKEN.get() {
                return Err(UnreadStatusItems::Taken);
            }
            let start = EXTRAS_START.get();
            if EXTRAS_READABLE.get() {
                return Ok(start);
            }
            Err(UnreadStatusItems::Partial(start))
        }
    }
}
#[cfg(target_os = "macos")]
#[allow(dead_code)]
#[path = "../src/tray/status_items.rs"]
mod status_items;

#[cfg(target_os = "macos")]
fn wait_for(label: &str, mut condition: impl FnMut() -> bool) {
    use objc2_foundation::{NSDate, NSRunLoop};
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while !condition() && std::time::Instant::now() < deadline {
        NSRunLoop::mainRunLoop().runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(0.01));
    }
    assert!(condition(), "{label}");
}

/// The triangle of an account to sign in again goes under the star, in the
/// room that the star takes, and in the same place without one.
#[cfg(target_os = "macos")]
fn check_account_marks() {
    use objc2::AnyThread;
    use objc2_app_kit::{
        NSAttributedStringNSStringDrawing as _, NSBitmapImageRep, NSColorSpace,
        NSDeviceRGBColorSpace, NSGraphicsContext,
    };
    use objc2_foundation::{NSPoint, NSSize};

    const SCALE: f64 = 8.0;
    // Where a color is: its middle, from the left and from the bottom.
    type Spot = Option<(f64, f64)>;
    // The width, then the middles of the star, of the badge and of the mark.
    let draw = |active_account, sign_in, value: Option<&str>, mark| -> (f64, Spot, Spot, Spot) {
        let title = status_items::chip_title(&menu_bar::Chip {
            id: "openai".into(),
            name: "Codex".into(),
            value: value.map(Into::into),
            stale: false,
            sign_in,
            level: None,
            active_account,
            mark,
        });
        let size = NSSize::new(80.0, 24.0);
        // SAFETY: AppKit allocates the planes of a plain RGBA bitmap.
        let bitmap = unsafe {
            NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
                NSBitmapImageRep::alloc(), std::ptr::null_mut(),
                (size.width * SCALE) as isize, (size.height * SCALE) as isize,
                8, 4, true, false, NSDeviceRGBColorSpace, 0, 0,
            )
        }
        .unwrap();
        bitmap.setSize(size);
        let context = NSGraphicsContext::graphicsContextWithBitmapImageRep(&bitmap).unwrap();
        NSGraphicsContext::setCurrentContext(Some(&context));
        title.drawAtPoint(NSPoint::new(0.0, 4.0));
        NSGraphicsContext::setCurrentContext(None);
        let middle = |wanted: fn([f64; 4]) -> bool| -> Spot {
            let (mut left, mut right, mut low, mut high) = (f64::MAX, 0.0f64, f64::MAX, 0.0f64);
            for y in 0..bitmap.pixelsHigh() {
                for x in 0..bitmap.pixelsWide() {
                    let color = bitmap
                        .colorAtX_y(x, y)
                        .and_then(|color| {
                            color.colorUsingColorSpace(&NSColorSpace::sRGBColorSpace())
                        })
                        .unwrap();
                    if wanted([
                        color.redComponent(),
                        color.greenComponent(),
                        color.blueComponent(),
                        color.alphaComponent(),
                    ]) {
                        let up = size.height - y as f64 / SCALE;
                        let across = x as f64 / SCALE;
                        (left, right) = (left.min(across), right.max(across));
                        (low, high) = (low.min(up), high.max(up));
                    }
                }
            }
            (left <= right).then_some(((left + right) / 2.0, (low + high) / 2.0))
        };
        (
            title.size().width,
            middle(|[red, green, blue, alpha]| {
                alpha > 0.9 && red > 0.9 && blue < 0.35 && green > 0.74
            }),
            middle(|[red, green, blue, alpha]| {
                alpha > 0.9 && red > 0.9 && blue < 0.35 && (0.45..0.68).contains(&green)
            }),
            middle(|[_, _, _, alpha]| alpha > 0.5),
        )
    };
    // A mark that covers all of its square, to see the corner that the badge takes.
    let square = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path fill="currentColor" d="M0 0h24v24H0z"/></svg>"#;
    // The height of a line of text is not the same on every display.
    let (_, _, _, mark) = draw(false, false, None, Some(square));
    let (mark_across, mark_up) = mark.expect("the mark alone");
    for value in [Some("11%"), None] {
        let (plain, no_star, no_badge, _) = draw(false, false, value, Some(square));
        assert_eq!((no_star, no_badge), (None, None));
        let (starred, star, no_badge, _) = draw(true, false, value, Some(square));
        assert!(starred > plain && star.is_some() && no_badge.is_none());
        for (active, width) in [(false, plain), (true, starred)] {
            let (badged, above, badge, _) = draw(active, true, value, Some(square));
            assert!((badged - width).abs() < 0.01, "{badged} instead of {width}");
            assert_eq!(above, star.filter(|_| active), "the badge moved the star");
            let (across, up) = badge.expect("the badge of a session that ended");
            let (right, down) = (across - mark_across, mark_up - up);
            assert!((1.0..7.5).contains(&right), "{right} right of the middle");
            assert!((1.0..7.5).contains(&down), "{down} below the middle");
        }
        // Without a mark, the name is what tells the provider.
        let (named, _, no_badge, _) = draw(false, false, value, None);
        let (badged, _, badge, _) = draw(false, true, value, None);
        assert!(no_badge.is_none() && badge.is_some() && badged > named);
    }
}

#[cfg(target_os = "macos")]
fn main() {
    use objc2_app_kit::{
        NSApplication, NSApplicationActivationPolicy, NSButton, NSStatusBar, NSWindow,
    };
    use objc2_foundation::{MainThreadMarker, NSDate, NSPoint, NSRunLoop};
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
    };

    if !std::env::args().any(|arg| arg == "--run-native") {
        println!("SKIP: AppKit requires an interactive desktop; opt in with --run-native");
        return;
    }

    let mtm = MainThreadMarker::new().expect("AppKit test runs on the main thread");
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    // Permission state is injected: this guide test never requests access,
    // reads the real TCC state or registers an app in System Settings.
    let granted = Rc::new(Cell::new(false));
    let checks = Rc::new(Cell::new(0));
    let changes = Rc::new(Cell::new(0));
    let notified = changes.clone();
    let permission = granted.clone();
    let observed = checks.clone();
    let guide = menu_space::accessibility_prompt::Guide::new(
        mtm,
        std::path::Path::new("/nonexistent/AI Usage Fixture.app"),
        Box::new(move || {
            observed.set(observed.get() + 1);
            permission.get()
        }),
        Box::new(move || notified.set(notified.get() + 1)),
    );
    guide.present(mtm);
    assert!(
        guide.alert.window().isVisible(),
        "the guide must return without a modal loop"
    );
    let done = guide.alert.buttons().firstObject().unwrap();
    assert!(
        !done.isEnabled(),
        "a configured switch is not proof of access"
    );
    for expected in [true, false] {
        granted.set(expected);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while done.isEnabled() != expected && std::time::Instant::now() < deadline {
            NSRunLoop::mainRunLoop().runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(0.01));
        }
        assert_eq!(
            done.isEnabled(),
            expected,
            "permission changes must update the guide"
        );
    }
    assert_eq!(
        changes.get(),
        2,
        "each permission transition must refresh the bar once"
    );
    // SAFETY: the guide retains the target for its native Cancel action.
    unsafe { guide.alert.buttons().objectAtIndex(1).performClick(None) };
    assert!(
        !guide.alert.window().isVisible(),
        "Cancel must close the modeless guide"
    );
    let stopped = checks.get();
    NSRunLoop::mainRunLoop().runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(0.6));
    assert_eq!(
        checks.get(),
        stopped,
        "closing the guide must stop its timer"
    );
    drop(guide);
    // The watch hears of both properties, and stops observing them as it ends.
    // AppKit observes them too, so only other objects can show the latter.
    {
        use native_menu_space::BarWatch;
        use objc2_foundation::{
            NSObject, NSObjectNSKeyValueObserverNotification,
            NSObjectNSKeyValueObservingCustomization, ns_string,
        };
        let keys = [
            ns_string!("currentSystemPresentationOptions"),
            ns_string!("menuBarOwningApplication"),
        ];
        let change = |objects: [&NSObject; 2]| {
            for (object, key) in objects.into_iter().zip(keys) {
                object.willChangeValueForKey(key);
                object.didChangeValueForKey(key);
            }
        };
        let reports = Rc::new(Cell::new(0));
        let count = || {
            let reports = reports.clone();
            move || reports.set(reports.get() + 1)
        };
        let watch = BarWatch::new(mtm, count());
        change([&app, &objc2_app_kit::NSWorkspace::sharedWorkspace()]);
        assert_eq!(reports.take(), 2, "the watch missed a change");
        drop(watch);
        let objects = keys.map(|_| NSObject::new());
        let observed = || objects.each_ref().map(|it| !it.observationInfo().is_null());
        assert_eq!(observed(), [false; 2]);
        let pairs = [(objects[0].clone(), keys[0]), (objects[1].clone(), keys[1])];
        let watch = BarWatch::over(mtm, pairs, count());
        assert_eq!(observed(), [true; 2]);
        change(objects.each_ref().map(|it| &**it));
        assert_eq!(reports.take(), 2);
        drop(watch);
        assert_eq!(observed(), [false; 2], "the watch left an observer behind");
    }
    let chart = tray_icon::TrayIconBuilder::new()
        .with_icon(tray_icon::Icon::from_rgba(vec![255; 16 * 16 * 4], 16, 16).unwrap())
        .with_menu_on_left_click(false)
        .build()
        .unwrap();
    let chart_button = chart.ns_status_item().unwrap().button(mtm).unwrap();
    let chart_actions = Rc::new(RefCell::new(Vec::new()));
    let received_chart = chart_actions.clone();
    status_items::install_chart_button(&chart_button, move |action| {
        received_chart.borrow_mut().push(action)
    });
    let real_icon = status_items::template_main_image(18.0);
    chart_button.setImage(Some(&real_icon));
    assert!(chart_button.image().unwrap().isTemplate());
    let native_cell = chart_button.cell().unwrap();
    status_items::mark_open(&chart_button, true);
    let chart_window = chart_button.window().unwrap();
    let chart_content = chart_window.contentView().unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
    while chart_window.frame().size.height == 0.0 && std::time::Instant::now() < deadline {
        NSRunLoop::mainRunLoop().runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(0.01));
    }
    chart_content.layoutSubtreeIfNeeded();
    status_items::fit_chart_button(&chart_button);
    assert!(
        !chart_button.isTransparent(),
        "the real template icon must use the native status-bar renderer"
    );
    assert_eq!(
        chart_button.cell().as_deref(),
        Some(native_cell.as_ref()),
        "resizing must preserve the native status cell and its interaction state"
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
    while chart_window.screen().is_none() && std::time::Instant::now() < deadline {
        NSRunLoop::mainRunLoop().runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(0.01));
    }
    let screen = chart_window
        .screen()
        .expect("status item attached to screen");
    let menu_height = (screen.frame().max().y - screen.visibleFrame().max().y)
        .max(NSStatusBar::systemStatusBar().thickness());
    NSRunLoop::mainRunLoop().runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(0.1));
    chart_content.layoutSubtreeIfNeeded();
    assert!(
        (chart_content.bounds().size.height - menu_height).abs() <= 1.0,
        "native status window must cover the menu bar, excluding its one-point separator"
    );
    assert_eq!(
        chart_button.bounds().size.height,
        chart_content.bounds().size.height,
        "main button must fill the native menu bar after AppKit layout"
    );
    assert_eq!(
        chart_button.bounds().size.height,
        chart_window.frame().size.height,
        "main button highlight must fill the menu bar height like provider buttons"
    );
    let original_target = chart_button
        .subviews()
        .into_iter()
        .find(|view| view.class().name().to_bytes() == b"TaoTrayTarget")
        .unwrap();
    assert!(
        original_target.isHidden(),
        "tray-icon must not receive the same press"
    );
    let chart_target = chart_button
        .subviews()
        .into_iter()
        .find(|view| view.class().name().to_bytes() == b"AiubChartTarget")
        .unwrap();
    let chart_presentation = chart_content
        .subviews()
        .into_iter()
        .find(|view| view.class().name().to_bytes() == b"AiubChartFill")
        .unwrap();
    assert_eq!(
        chart_content.subviews().firstObject().as_deref(),
        Some(chart_presentation.as_ref()),
        "fill must be behind the native glyph"
    );
    assert_eq!(chart_presentation.frame(), chart_button.bounds());
    let image_rect = chart_button
        .cell()
        .unwrap()
        .imageRectForBounds(chart_button.bounds());
    assert!(
        (image_rect.mid().x - chart_presentation.bounds().mid().x).abs() <= 1.0,
        "the main glyph must remain horizontally centered"
    );
    assert_eq!(
        chart_target.frame(),
        chart_button.bounds(),
        "tray-icon's event receiver must fill the expanded main button"
    );
    // tray-icon positions this child with the parent's frame. Reproduce a
    // refresh while AppKit has a four-point native inset.
    chart_target.setFrame(objc2_foundation::NSRect::new(
        NSPoint::new(0.0, 4.0),
        objc2_foundation::NSSize::new(chart_button.bounds().size.width, 22.0),
    ));
    status_items::fit_chart_button(&chart_button);
    assert_eq!(
        chart_target.frame(),
        chart_button.bounds(),
        "a displaced event receiver must recover after refresh"
    );
    let constraint_count = chart_content.constraints().len();
    for side in [16, 18, 20, 18] {
        chart
            .set_icon(Some(
                tray_icon::Icon::from_rgba(vec![255; (side * side * 4) as usize], side, side)
                    .unwrap(),
            ))
            .unwrap();
        chart.set_icon_as_template(true);
        chart.set_title(Some(""));
        chart.set_tooltip(Some("AI Usage test")).unwrap();
        chart_button.setImage(Some(&real_icon));
        NSRunLoop::mainRunLoop().runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(0.01));
        chart_content.layoutSubtreeIfNeeded();
        assert_eq!(
            chart_button.bounds().size.height,
            chart_content.bounds().size.height,
            "changing the icon must not restore AppKit's vertical inset"
        );
        assert_eq!(
            chart_target.frame(),
            chart_button.bounds(),
            "event receiver must follow the full button after an icon update"
        );
        status_items::fit_chart_button(&chart_button);
        status_items::install_chart_button(&chart_button, |_| panic!("receiver installed twice"));
        assert!(
            original_target.isHidden(),
            "refresh must not reactivate the old receiver"
        );
        assert_eq!(chart_button.image().as_deref(), Some(real_icon.as_ref()));
        assert_eq!(
            chart_button.cell().as_deref(),
            Some(native_cell.as_ref()),
            "icon, title and tooltip refreshes must preserve the system cell"
        );
        assert_eq!(
            chart_content.constraints().len(),
            constraint_count,
            "repeated updates must not duplicate layout constraints"
        );
    }
    use objc2_app_kit::{NSEvent, NSEventModifierFlags, NSEventType};
    use status_items::ChartAction;
    use tray_icon::MouseButton;
    let check_fill = |active: bool| {
        let bitmap = chart_presentation
            .bitmapImageRepForCachingDisplayInRect(chart_presentation.bounds())
            .unwrap();
        chart_presentation
            .cacheDisplayInRect_toBitmapImageRep(chart_presentation.bounds(), &bitmap);
        // The menu bar's own capsule on macOS 27: 24 points tall, centered.
        let scale = bitmap.pixelsHigh() as f64 / chart_presentation.bounds().size.height;
        let mid = chart_presentation.bounds().size.height / 2.0;
        let alpha_at = |y: f64| {
            bitmap
                .colorAtX_y(bitmap.pixelsWide() / 2, (y * scale) as isize)
                .unwrap()
                .alphaComponent()
        };
        for y in [mid - 11.0, mid, mid + 11.0] {
            assert_eq!(alpha_at(y) > 0.05, active, "capsule fill at {y}");
        }
        for y in [mid - 13.5, mid + 13.5] {
            assert!(alpha_at(y) < 0.05, "no fill outside the capsule at {y}");
        }
        assert!(
            !chart_button.isHighlighted(),
            "no independent native pressed state"
        );
    };
    let event = |kind, x, y| {
        NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
        kind, NSPoint::new(x, y), NSEventModifierFlags::empty(), 0.0,
        chart_window.windowNumber(), None, 0, 1, 1.0,
    ).unwrap()
    };
    let center = chart_button.bounds().mid();
    let old_events = tray_icon::TrayIconEvent::receiver();
    while old_events.try_recv().is_ok() {}
    for y in [1.0, center.y, chart_window.frame().size.height - 1.0] {
        let hit = chart_content
            .hitTest(NSPoint::new(center.x, y))
            .expect("main button edge");
        assert_eq!(
            hit, chart_target,
            "all edges must route to the single main receiver"
        );
        for (down, up, mouse_button) in [
            (
                NSEventType::LeftMouseDown,
                NSEventType::LeftMouseUp,
                MouseButton::Left,
            ),
            (
                NSEventType::RightMouseDown,
                NSEventType::RightMouseUp,
                MouseButton::Right,
            ),
        ] {
            chart_actions.borrow_mut().clear();
            status_items::mark_open(&chart_button, false);
            check_fill(false);
            let down_event = event(down, center.x, y);
            let up_event = event(up, center.x, y);
            match mouse_button {
                MouseButton::Left => hit.mouseDown(&down_event),
                MouseButton::Right => hit.rightMouseDown(&down_event),
                MouseButton::Middle => hit.otherMouseDown(&down_event),
            }
            assert_eq!(*chart_actions.borrow(), vec![ChartAction::Pressed]);
            check_fill(true); // held down, before any action or host round trip
            status_items::fit_chart_button(&chart_button);
            status_items::mark_open(&chart_button, false); // data refresh while held
            check_fill(true);
            match mouse_button {
                MouseButton::Left => hit.mouseUp(&up_event),
                MouseButton::Right => hit.rightMouseUp(&up_event),
                MouseButton::Middle => hit.otherMouseUp(&up_event),
            }
            check_fill(true); // no blank frame while the host handles release
            status_items::mark_open(&chart_button, false); // refresh before the host sees Up
            check_fill(true);
            assert_eq!(
                *chart_actions.borrow(),
                vec![ChartAction::Pressed, ChartAction::Released(mouse_button)]
            );
            assert!(
                old_events.try_recv().is_err(),
                "the original receiver must not duplicate clicks"
            );
            status_items::mark_open(&chart_button, true);
            status_items::acknowledge_chart_click(&chart_button);
            check_fill(true);
            status_items::mark_open(&chart_button, false);
            check_fill(false);
        }
    }
    // A release without a matching press must not open anything.
    chart_actions.borrow_mut().clear();
    chart_target.mouseUp(&event(NSEventType::LeftMouseUp, center.x, center.y));
    assert!(chart_actions.borrow().is_empty());
    // A lost up must not prevent the next gesture, including another button.
    chart_target.mouseDown(&event(NSEventType::LeftMouseDown, center.x, center.y));
    chart_target.rightMouseDown(&event(NSEventType::RightMouseDown, center.x, center.y));
    chart_target.mouseUp(&event(NSEventType::LeftMouseUp, center.x, center.y));
    chart_target.rightMouseUp(&event(NSEventType::RightMouseUp, center.x, center.y));
    assert_eq!(
        *chart_actions.borrow(),
        vec![
            ChartAction::Pressed,
            ChartAction::Pressed,
            ChartAction::Released(MouseButton::Right)
        ]
    );
    status_items::acknowledge_chart_click(&chart_button);
    check_fill(false);
    chart_actions.borrow_mut().clear();
    // Leaving the button cancels its pressed fill; re-entering restores it.
    chart_target.mouseDown(&event(NSEventType::LeftMouseDown, center.x, center.y));
    chart_target.mouseDragged(&event(NSEventType::LeftMouseDragged, -5.0, center.y));
    check_fill(false);
    chart_target.mouseDragged(&event(NSEventType::LeftMouseDragged, center.x, center.y));
    check_fill(true);
    chart_target.mouseUp(&event(NSEventType::LeftMouseUp, -5.0, center.y));
    check_fill(false);
    assert_eq!(
        *chart_actions.borrow(),
        vec![ChartAction::Pressed, ChartAction::Cancelled]
    );
    // An interrupted press clears on explicit host cancellation, and its late
    // release cannot toggle the menu. The open fill survives cancelling a press.
    for open in [false, true] {
        status_items::mark_open(&chart_button, open);
        chart_actions.borrow_mut().clear();
        chart_target.mouseDown(&event(NSEventType::LeftMouseDown, center.x, center.y));
        check_fill(true);
        status_items::cancel_chart_press(&chart_button);
        check_fill(open);
        chart_target.mouseUp(&event(NSEventType::LeftMouseUp, center.x, center.y));
        assert_eq!(
            *chart_actions.borrow(),
            vec![ChartAction::Pressed],
            "host cancellation must not echo and erase a subsequent provider press"
        );
    }
    status_items::mark_open(&chart_button, false);
    check_fill(false);
    chart_presentation.removeFromSuperview();
    status_items::fit_chart_button(&chart_button);
    assert_eq!(
        chart_content.subviews().firstObject().as_deref(),
        Some(chart_presentation.as_ref()),
        "detached fill must be reattached before constraints are activated"
    );
    status_items::mark_open(&chart_button, true);
    check_fill(true);
    status_items::mark_open(&chart_button, false);
    assert!(
        chart_button.layer().unwrap().backgroundColor().is_none(),
        "only the sibling fill owns the background"
    );
    // macOS 27: the menu bar draws the press capsule itself. A press drawn
    // here too stacks a second, differently sized highlight on it.
    status_items::use_system_highlight(&chart_button);
    chart_actions.borrow_mut().clear();
    chart_target.mouseDown(&event(NSEventType::LeftMouseDown, center.x, center.y));
    check_fill(false);
    chart_target.mouseUp(&event(NSEventType::LeftMouseUp, center.x, center.y));
    check_fill(false);
    status_items::acknowledge_chart_click(&chart_button);
    // Opened without a session (the keyboard shortcut): the same capsule.
    status_items::mark_open(&chart_button, true);
    check_fill(true);
    status_items::mark_open(&chart_button, false);
    check_account_marks();
    let session_item = NSStatusBar::systemStatusBar().statusItemWithLength(-1.0);
    let session = status_items::ExpandedSession::attach(&session_item, |_| {});
    let supported = objc2_foundation::NSObjectProtocol::respondsToSelector(
        &*session_item,
        objc2::sel!(expandedInterfaceSession),
    );
    assert_eq!(
        session.is_some(),
        supported,
        "session only where the OS has it"
    );
    if let Some(session) = &session {
        assert!(!session.active() && !session.open_before(f64::MAX));
        session.sync(false);
    }
    drop(session);
    NSStatusBar::systemStatusBar().removeStatusItem(&session_item);
    let actions = Rc::new(RefCell::new(Vec::new()));
    let received = actions.clone();
    let mut items = status_items::ProviderItems::new(mtm, move |action| {
        received.borrow_mut().push(action);
    });
    let chips: Vec<_> = ["anthropic", "openai"]
        .into_iter()
        .map(|id| menu_bar::Chip {
            id: id.into(),
            name: id.into(),
            value: Some("0%".into()),
            stale: false,
            sign_in: false,
            level: None,
            active_account: false,
            mark: None,
        })
        .collect();
    let tips = chips
        .iter()
        .map(|chip| status_items::tooltip_line(chip, false))
        .collect::<Vec<_>>();
    let primary = objc2_app_kit::NSScreen::screens(mtm)
        .firstObject()
        .unwrap()
        .frame();
    menu_space::MENU_END.set(Some(menu_space::MenuEnd {
        x: Some(primary.origin.x + 100.0),
        laid_out: true,
    }));
    menu_space::EXTRAS_START.set(Some(primary.max().x - 100.0));
    items.sync(&chips, &tips, true, None);
    wait_for(
        "centered items become visible after the first measurement",
        || items.frames().len() == chips.len(),
    );

    items.highlight(None);
    for window in app.windows() {
        if let Some(content) = window.contentView() {
            content.layoutSubtreeIfNeeded();
        }
        window.displayIfNeeded();
    }
    objc2_quartz_core::CATransaction::flush();
    let frames = items.frames();
    assert_eq!(frames.len(), 2);
    for (index, (_, frame)) in frames.iter().enumerate() {
        let window = app
            .windows()
            .into_iter()
            .find(|window| {
                let bounds = window.frame();
                frame.origin.x >= bounds.origin.x
                    && frame.origin.x + frame.size.width <= bounds.origin.x + bounds.size.width
                    && frame.origin.y >= bounds.origin.y
                    && frame.origin.y + frame.size.height <= bounds.origin.y + bounds.size.height
            })
            .expect("provider panel");
        assert!(frame.size.height >= NSStatusBar::systemStatusBar().thickness());
        assert_eq!(
            frame.size.height,
            window.frame().size.height,
            "provider {index} must accept clicks across the entire menu bar height"
        );
        let content = window.contentView().expect("provider content");
        for y in [
            1.0,
            window.frame().size.height / 2.0,
            window.frame().size.height - 1.0,
        ] {
            // Switching providers must keep the inactive sibling clickable.
            items.highlight(Some(1 - index));
            let screen_point = || {
                // App activation can recenter the strip between two clicks.
                let current = items.frames()[index].1;
                NSPoint::new(
                    current.origin.x + current.size.width / 2.0,
                    current.origin.y + y,
                )
            };
            // WindowServer receives AppKit/CoreAnimation updates asynchronously.
            // Pump until the observable hit region arrives, with a bounded failure.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
            while NSWindow::windowNumberAtPoint_belowWindowWithWindowNumber(screen_point(), 0, mtm)
                != window.windowNumber()
                && std::time::Instant::now() < deadline
            {
                NSRunLoop::mainRunLoop().runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(0.01));
            }
            assert_eq!(
                NSWindow::windowNumberAtPoint_belowWindowWithWindowNumber(screen_point(), 0, mtm),
                window.windowNumber(),
                "WindowServer must route physical clicks to provider {index} at height {y}",
            );
            let screen_point = screen_point();
            let point = NSPoint::new(
                screen_point.x - window.frame().origin.x,
                screen_point.y - window.frame().origin.y,
            );
            let hit = content.hitTest(point).expect("hit at menu bar edge");
            let button = hit
                .downcast_ref::<NSButton>()
                .expect("edge hits provider button");
            assert_eq!(button.tag(), index as isize);
            // SAFETY: ProviderItems owns the live action target. Hit-testing
            // above covers routing; do not make control tracking depend on
            // where the user's physical pointer happens to be during the test.
            unsafe { button.performClick(None) };
            assert_eq!(
                *actions.borrow(),
                vec![status_items::ItemAction::Click {
                    index,
                    right: false
                },],
                "each hit-tested button must dispatch exactly one provider click"
            );
            actions.borrow_mut().clear();
            items.highlight(Some(index));
            let capsule = button
                .layer()
                .and_then(|layer| unsafe { layer.sublayers() })
                .and_then(|layers| layers.firstObject())
                .expect("open capsule layer");
            let bounds = button.bounds();
            assert_eq!(
                capsule.frame().size.height,
                24.0_f64.min(bounds.size.height)
            );
            assert_eq!(capsule.frame().size.width, bounds.size.width);
            assert_eq!(capsule.cornerRadius(), capsule.frame().size.height / 2.0);
            assert!(capsule.backgroundColor().is_some(), "open provider capsule");
        }
    }
    // An open provider holds the panel: a wider title moves it only once the
    // provider closes, so its popover stays where it opened.
    let panel = app
        .windows()
        .into_iter()
        .find(|window| {
            window.level() == objc2_app_kit::NSStatusWindowLevel
                && window
                    .contentView()
                    .is_some_and(|view| view.downcast_ref::<objc2_app_kit::NSStackView>().is_some())
        })
        .expect("centered providers' panel");
    items.highlight(Some(0));
    let held = panel.frame();
    let wider: Vec<_> = chips
        .iter()
        .map(|chip| menu_bar::Chip {
            id: chip.id.clone(),
            name: chip.name.clone(),
            value: Some("100% · 100%".into()),
            stale: false,
            sign_in: false,
            level: None,
            active_account: false,
            mark: None,
        })
        .collect();
    let wider_tips = wider
        .iter()
        .map(|chip| status_items::tooltip_line(chip, false))
        .collect::<Vec<_>>();
    items.sync(&wider, &wider_tips, true, None);
    assert_eq!(
        panel.frame(),
        held,
        "an open provider's panel must stay put"
    );
    // Nor does a rebuild, as when a provider comes or goes.
    let more: Vec<_> = ["anthropic", "openai", "zai"]
        .into_iter()
        .map(|id| menu_bar::Chip {
            id: id.into(),
            name: id.into(),
            value: Some("0%".into()),
            stale: false,
            sign_in: false,
            level: None,
            active_account: false,
            mark: None,
        })
        .collect();
    let more_tips = more
        .iter()
        .map(|chip| status_items::tooltip_line(chip, false))
        .collect::<Vec<_>>();
    items.sync(&more, &more_tips, true, None);
    assert_eq!(
        panel.frame(),
        held,
        "a rebuild must not move an open provider's panel"
    );
    assert!(
        panel.isVisible(),
        "the panel stays on screen through a rebuild"
    );
    items.highlight(None);
    assert!(
        panel.frame().size.width > held.size.width,
        "the panel fits its providers again once none is open"
    );
    // A display transition can move the panel before the menu bar has finished
    // laying out. Recovery must not require a click or a different menu end.
    let placed = panel.frame();
    let workspace = objc2_app_kit::NSWorkspace::sharedWorkspace().notificationCenter();
    // Closing the popover can reactivate the same regular app that owned the
    // menu bar throughout. That must not order the providers off and on again.
    for activation_first in [true, false] {
        items.highlight(Some(0));
        if !activation_first {
            items.highlight(None);
        }
        assert_eq!(menu_space::MENU_OWNER.get(), Some(42));
        // SAFETY: this fixture posts the workspace notification on the main
        // thread, with the same menu owner as before the popover opened.
        unsafe {
            workspace.postNotificationName_object(
                objc2_app_kit::NSWorkspaceDidActivateApplicationNotification,
                None,
            );
        }
        assert!(
            panel.isVisible(),
            "closing over the same menu owner must not hide the strip"
        );
        if activation_first {
            items.highlight(None);
        }
        assert!(
            panel.isVisible(),
            "clearing the highlight must keep the strip visible"
        );
        assert_eq!(panel.frame(), placed, "the visible strip must not jump");
    }
    let notifications = unsafe {
        [
            (
                workspace.clone(),
                objc2_app_kit::NSWorkspaceScreensDidWakeNotification,
            ),
            (
                workspace.clone(),
                objc2_app_kit::NSWorkspaceDidWakeNotification,
            ),
            (
                objc2_foundation::NSNotificationCenter::defaultCenter(),
                objc2_app_kit::NSApplicationDidChangeScreenParametersNotification,
            ),
        ]
    };
    for (center, name) in &notifications {
        let displaced = objc2_foundation::NSRect::new(
            NSPoint::new(placed.origin.x + 80.0, placed.origin.y),
            placed.size,
        );
        panel.setFrame_display(displaced, true);
        // SAFETY: these notifications have no object-specific contract here;
        // every observer runs synchronously on this main thread.
        unsafe { center.postNotificationName_object(name, None) };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while panel.frame() != placed && std::time::Instant::now() < deadline {
            NSRunLoop::mainRunLoop().runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(0.01));
        }
        assert_eq!(
            panel.frame(),
            placed,
            "{name}: display recovery must recenter without user interaction"
        );
        // Simulate a layout arriving after the synchronous notification. The
        // menus have not changed, but the panel still needs another placement.
        panel.setFrame_display(displaced, true);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while panel.frame() != placed && std::time::Instant::now() < deadline {
            NSRunLoop::mainRunLoop().runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(0.01));
        }
        assert_eq!(
            panel.frame(),
            placed,
            "{name}: retry placement even when the menu end has not changed"
        );
    }
    // Activation often follows wake. It must not cancel display settling just
    // because the newly active app's menus can already be read.
    unsafe {
        workspace.postNotificationName_object(
            objc2_app_kit::NSWorkspaceScreensDidWakeNotification,
            None,
        );
        workspace.postNotificationName_object(
            objc2_app_kit::NSWorkspaceDidActivateApplicationNotification,
            None,
        );
    }
    panel.setFrame_display(
        objc2_foundation::NSRect::new(
            NSPoint::new(placed.origin.x + 80.0, placed.origin.y),
            placed.size,
        ),
        true,
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while panel.frame() != placed && std::time::Instant::now() < deadline {
        NSRunLoop::mainRunLoop().runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(0.01));
    }
    assert_eq!(
        panel.frame(),
        placed,
        "application activation must not cancel display recovery"
    );
    // Keep the popover anchor while it is still in the primary menu bar.
    items.highlight(Some(0));
    let held_after_wake = objc2_foundation::NSRect::new(
        NSPoint::new(placed.origin.x + 40.0, placed.origin.y),
        placed.size,
    );
    panel.setFrame_display(held_after_wake, true);
    unsafe {
        workspace.postNotificationName_object(
            objc2_app_kit::NSWorkspaceScreensDidWakeNotification,
            None,
        );
    }
    NSRunLoop::mainRunLoop().runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(0.6));
    assert_eq!(
        panel.frame(),
        held_after_wake,
        "wake keeps an open provider anchored"
    );
    // But a panel still marked visible on the previous display must recover.
    panel.setFrame_display(
        objc2_foundation::NSRect::new(
            NSPoint::new(placed.origin.x, placed.origin.y - 100.0),
            placed.size,
        ),
        true,
    );
    unsafe {
        workspace.postNotificationName_object(
            objc2_app_kit::NSWorkspaceScreensDidWakeNotification,
            None,
        );
    }
    wait_for("wake recovers an off-bar open provider", || {
        panel.isVisible() && panel.frame() == placed
    });
    items.highlight(None);
    // A foreground app may grow its menus without activating again.
    let edge = placed.max().x + 60.0;
    menu_space::TRUSTED.set(true);
    menu_space::EXTRAS_START.set(Some(edge));
    menu_space::MENU_END.set(Some(menu_space::MenuEnd {
        x: Some(edge - 1.0),
        laid_out: true,
    }));
    items.highlight(Some(0));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while panel.isVisible() && std::time::Instant::now() < deadline {
        NSRunLoop::mainRunLoop().runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(0.01));
    }
    assert!(
        !panel.isVisible(),
        "a held strip must hide when menus leave only one point"
    );
    assert!(
        items.frames().is_empty(),
        "hidden providers have no click targets"
    );
    let right = primary.max().x - 125.0;
    let left = primary.origin.x + 150.0;
    let menu_end = |x, laid_out| Some(menu_space::MenuEnd { x, laid_out });
    menu_space::EXTRAS_START.set(Some(right));
    menu_space::MENU_END.set(menu_end(Some(left), true));
    let screen = objc2_app_kit::NSScreen::screens(mtm).firstObject().unwrap();
    let housing = menu_space::camera_housing(&screen);
    let stack = panel
        .contentView()
        .and_then(|view| view.downcast::<objc2_app_kit::NSStackView>().ok())
        .expect("centered providers' stack");
    let whole = || stack.arrangedSubviews().iter().all(|view| !view.isHidden());
    let between = |left, right| {
        let (left, right) = menu_space::free_span(left, right, housing);
        let expected = menu_space::centered_x(panel.frame().size.width, left, right);
        panel.isVisible() && Some(panel.frame().origin.x) == expected
    };
    let centered = |left, right| whole() && between(left, right);
    wait_for(
        "shorter menus restore the strip without another activation",
        || centered(left, right),
    );
    // One slow status-item host must not flash the strip out and back in.
    items.highlight(Some(0));
    let anchored = panel.frame();
    let mut wide = more.clone();
    wide[0].value = Some("12345%".into());
    items.sync(&wide, &more_tips, true, None);
    assert_eq!(panel.frame(), anchored, "refresh keeps the active anchor");

    menu_space::EXTRAS_READABLE.set(false);
    let wait_for_read = |label, observed: std::sync::mpsc::Receiver<()>| {
        let mut captured = false;
        wait_for(label, || {
            captured |= observed.try_recv().is_ok();
            captured
        });
    };
    let (unread, release_unread) = menu_space::delay_one_read();
    wait_for_read("worker captured the unread status items", unread);
    menu_space::EXTRAS_READABLE.set(true);
    let (retry, release_retry) = menu_space::delay_one_read();
    release_unread.send(()).unwrap();
    wait_for_read("the unread result triggered a retry", retry);
    assert!(
        panel.isVisible(),
        "one unread status sample flashed the strip"
    );
    assert_eq!(
        panel.frame().origin,
        anchored.origin,
        "one unread sample moved the active anchor"
    );
    assert!(
        panel.frame().max().x <= right,
        "the active anchor still fits"
    );
    wait_for(
        "a stalled retry expires without keeping stale bounds",
        || !panel.isVisible(),
    );
    release_retry.send(()).unwrap();
    wait_for("a complete retry restores placement", || {
        centered(left, right)
    });

    items.highlight(None);
    items.sync(&more, &more_tips, true, None);
    let shifted_left = left + 100.0;
    menu_space::MENU_END.set(menu_end(Some(shifted_left), true));
    wait_for(
        "menus changed within the same app recenter the strip",
        || centered(shifted_left, right),
    );
    items.highlight(Some(0));
    let anchored = panel.frame();
    menu_space::EXTRAS_START.set(Some(right - 50.0));
    NSRunLoop::mainRunLoop().runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(1.2));
    assert!(panel.isVisible(), "the open provider's strip still fits");
    assert_eq!(
        panel.frame(),
        anchored,
        "the open provider keeps its anchor"
    );
    items.highlight(None);
    wait_for("changing status items recenters the strip", || {
        centered(shifted_left, right - 50.0)
    });
    menu_space::MENU_OWNER.set(Some(43));
    for notification in unsafe {
        [
            objc2_app_kit::NSWorkspaceDidActivateApplicationNotification,
            objc2_app_kit::NSWorkspaceActiveSpaceDidChangeNotification,
        ]
    } {
        items.highlight(Some(0));
        let prior = panel.frame();
        panel.setFrame_display(
            objc2_foundation::NSRect::new(
                NSPoint::new(prior.origin.x + 8.0, prior.origin.y),
                prior.size,
            ),
            true,
        );
        // SAFETY: these are workspace notifications delivered on the main thread.
        unsafe { workspace.postNotificationName_object(notification, None) };
        wait_for("a new app or Space recenters an open provider", || {
            centered(shifted_left, right - 50.0)
        });
        items.highlight(None);
    }
    // The workspace can publish the new owner after the activation event.
    unsafe {
        workspace.postNotificationName_object(
            objc2_app_kit::NSWorkspaceDidActivateApplicationNotification,
            None,
        );
    }
    assert!(
        panel.isVisible(),
        "activation alone must leave the strip visible"
    );
    menu_space::MENU_END.set(menu_end(None, false));
    menu_space::MENU_OWNER.set(Some(44));
    wait_for("late owner update hides the previous strip", || {
        !panel.isVisible()
    });
    menu_space::MENU_END.set(menu_end(Some(shifted_left), true));
    wait_for(
        "late owner update restores the strip after measurement",
        || centered(shifted_left, right - 50.0),
    );
    // A scan of the old Space finishing after a switch must never restore its overlay.
    let (observed, release) = menu_space::delay_one_read();
    let mut captured = false;
    wait_for("worker captured the old menu boundary", || {
        captured |= observed.try_recv().is_ok();
        captured
    });
    menu_space::MENU_END.set(menu_end(Some(right - 1.0), true));
    unsafe {
        workspace.postNotificationName_object(
            objc2_app_kit::NSWorkspaceActiveSpaceDidChangeNotification,
            None,
        );
    }
    release.send(()).unwrap();
    let until = std::time::Instant::now() + std::time::Duration::from_millis(600);
    while std::time::Instant::now() < until {
        NSRunLoop::mainRunLoop().runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(0.01));
        assert!(
            !panel.isVisible(),
            "a stale reply reopened the strip over crowded menus"
        );
    }
    menu_space::MENU_END.set(menu_end(Some(shifted_left), true));
    wait_for("room returns before fullscreen", || {
        centered(shifted_left, right - 50.0)
    });
    menu_space::report_change();
    menu_space::BAR_AVAILABLE.set(false);
    unsafe {
        workspace.postNotificationName_object(
            objc2_app_kit::NSWorkspaceActiveSpaceDidChangeNotification,
            None,
        );
    }
    let until = std::time::Instant::now() + std::time::Duration::from_millis(600);
    while std::time::Instant::now() < until {
        assert!(!panel.isVisible(), "the strip showed in fullscreen");
        NSRunLoop::mainRunLoop().runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(0.01));
    }
    items.sync(&more, &more_tips, true, None);
    assert!(
        !panel.isVisible(),
        "refresh in fullscreen must not order the overlay front"
    );
    menu_space::BAR_AVAILABLE.set(true);
    wait_for("leaving fullscreen restores the current placement", || {
        centered(shifted_left, right - 50.0)
    });
    // The strip acts on either change at the first tick after the system reports
    // it, and as an app comes to the front. It also asks by itself every 750 ms,
    // which is five or six ticks.
    let ticked = || {
        let seen = menu_space::TICKS.get();
        wait_for("the strip checks the bar", || {
            menu_space::TICKS.get() > seen
        });
    };
    let activate = || unsafe {
        workspace.postNotificationName_object(
            objc2_app_kit::NSWorkspaceDidActivateApplicationNotification,
            None,
        );
    };
    let ask_again = || {
        menu_space::report_change();
        let asked = menu_space::ASKED.get();
        wait_for("the strip asks the system again", || {
            menu_space::ASKED.get() > asked
        });
    };
    let leaves_within = |ticks: u64, label: &str| {
        let seen = menu_space::TICKS.get();
        wait_for(label, || !panel.isVisible());
        let took = menu_space::TICKS.get() - seen;
        assert!(took <= ticks, "{label}: only after {took} ticks");
    };
    let undo = || {
        if !menu_space::BAR_AVAILABLE.get() {
            ticked();
            ticked();
            assert!(!panel.isVisible(), "the strip returned to a hidden bar");
        }
        menu_space::BAR_AVAILABLE.set(true);
        menu_space::MENU_OWNER.set(Some(44));
        menu_space::EXTRAS_START.set(Some(right - 50.0));
        menu_space::report_change();
        wait_for("the strip returns once the change is undone", || {
            centered(shifted_left, right - 50.0)
        });
        ask_again();
    };
    ask_again();
    for change in [
        || menu_space::BAR_AVAILABLE.set(false),
        || menu_space::MENU_OWNER.set(Some(46)),
    ] {
        change();
        menu_space::report_change();
        leaves_within(1, "a reported change hides the strip");
        undo();
        change();
        activate();
        assert!(!panel.isVisible(), "the strip ignored an activation");
        undo();
        change();
        leaves_within(6, "an unreported change hides the strip");
        undo();
    }
    // That tick comes at once, instead of 150 ms after the last.
    let soonest = (0..3).map(|_| {
        ticked();
        let reported = std::time::Instant::now();
        menu_space::report_change();
        ticked();
        reported.elapsed()
    });
    let soonest = soonest.min().unwrap();
    assert!(
        soonest < std::time::Duration::from_millis(75),
        "a report waited {soonest:?} for a tick"
    );
    // A report that comes in the middle of a tick is for the next one: while
    // the system answers, after it said that the bar shows, or as the strip
    // takes another size.
    menu_space::during_the_next_answer(|| {
        menu_space::BAR_AVAILABLE.set(false);
        menu_space::report_change();
    });
    menu_space::report_change();
    wait_for("the bar hides as the system answers", || {
        !menu_space::BAR_AVAILABLE.get()
    });
    leaves_within(1, "a report while the system answers hides the strip");
    undo();
    let resized = block2::RcBlock::new(|_: std::ptr::NonNull<objc2_foundation::NSNotification>| {
        menu_space::BAR_AVAILABLE.set(false);
        menu_space::report_change();
    });
    let notifications = objc2_foundation::NSNotificationCenter::defaultCenter();
    // SAFETY: without a queue the block runs here, on the main thread, where the
    // panel resizes.
    let observer = unsafe {
        notifications.addObserverForName_object_queue_usingBlock(
            Some(objc2_app_kit::NSWindowDidResizeNotification),
            Some(&panel),
            None,
            &resized,
        )
    };
    menu_space::EXTRAS_START.set(Some(shifted_left + panel.frame().size.width - 1.0));
    wait_for("the bar hides as the strip takes another size", || {
        !menu_space::BAR_AVAILABLE.get()
    });
    // SAFETY: the observer comes from this center.
    unsafe { notifications.removeObserver(observer.as_ref()) };
    leaves_within(1, "a report while the strip resizes hides it");
    undo();
    // With no change, 12 ticks are 1.8 s: the strip asks two or three times.
    let asked = || [menu_space::ASKED.get(), menu_space::ASKED_OWNER.get()];
    let (looked, before) = (menu_space::TICKS.get(), asked());
    wait_for("the strip keeps looking at the bar", || {
        menu_space::TICKS.get() >= looked + 12
    });
    for (now, before) in asked().into_iter().zip(before) {
        let times = now - before;
        assert!(times <= 4, "12 ticks asked the system {times} times");
    }
    menu_space::MENU_END.set(menu_end(Some(left), false));
    menu_space::MENU_OWNER.set(Some(45));
    unsafe {
        workspace.postNotificationName_object(
            objc2_app_kit::NSWorkspaceDidActivateApplicationNotification,
            None,
        );
    }
    assert!(
        !panel.isVisible(),
        "unsettled menus must not use the previous app's layout"
    );
    wait_for(
        "a permanently undrawn last menu still permits a stable visible boundary",
        || centered(left, right - 50.0),
    );
    menu_space::TRUSTED.set(false);
    menu_space::MENU_END.set(menu_end(Some(left), true));
    NSRunLoop::mainRunLoop().runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(1.3));
    assert!(
        !panel.isVisible(),
        "unreadable menu boundaries keep the overlay hidden"
    );
    menu_space::TRUSTED.set(true);
    wait_for("regaining permission restores placement", || {
        centered(left, right - 50.0)
    });
    // Even after a wake round, later application activation must recover from
    // incomplete menus without another activation.
    unsafe {
        workspace.postNotificationName_object(
            objc2_app_kit::NSWorkspaceScreensDidWakeNotification,
            None,
        );
    }
    menu_space::MENU_END.set(menu_end(None, false));
    unsafe {
        workspace.postNotificationName_object(
            objc2_app_kit::NSWorkspaceDidActivateApplicationNotification,
            None,
        );
    }
    NSRunLoop::mainRunLoop().runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(0.65));
    menu_space::MENU_END.set(menu_end(Some(left), true));
    wait_for("late menu measurement after wake", || {
        centered(left, right - 50.0)
    });
    // Move only this harness's chart window. The host does not sync again:
    // wake must resolve the item's live frame instead of its old coordinate.
    let chart_item = chart.ns_status_item().expect("native chart item");
    let chart_window = chart_item
        .button(mtm)
        .and_then(|button| button.window())
        .expect("native chart window");
    let original_chart = chart_window.frame();
    items.sync(&more, &more_tips, true, Some(chart_item.clone()));
    wait_for("the strip settles next to the chart item", || {
        panel.isVisible()
    });
    menu_space::EXTRAS_READABLE.set(false);
    wait_for(
        "an unread extra hides the strip even with a chart anchor",
        || !panel.isVisible(),
    );
    menu_space::EXTRAS_START.set(None);
    menu_space::EXTRAS_READABLE.set(true);
    wait_for("a complete empty scan allows the chart anchor", || {
        panel.isVisible()
    });
    menu_space::EXTRAS_START.set(Some(right - 50.0));
    let shifted_chart = objc2_foundation::NSRect::new(
        NSPoint::new(
            left + panel.frame().size.width + 40.0,
            original_chart.origin.y,
        ),
        original_chart.size,
    );
    chart_window.setFrame_display(shifted_chart, true);
    assert_eq!(
        chart_window.frame(),
        shifted_chart,
        "fixture chart has moved"
    );
    unsafe {
        workspace.postNotificationName_object(
            objc2_app_kit::NSWorkspaceScreensDidWakeNotification,
            None,
        );
    }
    wait_for(
        "wake must clear the chart's live position without another host sync",
        || panel.isVisible() && panel.frame().max().x <= shifted_chart.origin.x,
    );
    wait_for(
        "the status item scan receives the chart's live edge",
        || menu_space::OWN_START.get() == Some(shifted_chart.origin.x),
    );
    // From here on the item moves with no notification, as it does when an app
    // to its right gains or loses an item. Those before it may move along.
    let end = left + panel.frame().size.width;
    let place = |own: Option<f64>| {
        let (x, y) = own.map_or((end + 100.0, -200.0), |x| (x, 0.0));
        let origin = NSPoint::new(x, original_chart.origin.y + y);
        chart_window.setFrame_display(
            objc2_foundation::NSRect::new(origin, original_chart.size),
            true,
        );
    };
    let before =
        |own: Option<f64>, others: f64| centered(left, own.map_or(others, |x| x.min(others)));
    let settle = |own: Option<f64>, others: f64| {
        place(own);
        menu_space::EXTRAS_START.set(Some(others));
        wait_for("the strip settles before the first item", || {
            menu_space::OWN_START.get() == own && before(own, others)
        });
    };
    let park = |label| {
        let (parked, release) = menu_space::delay_one_read();
        wait_for_read(label, parked);
        release
    };
    // Ends the parked reading, and parks the one that follows. A regular one
    // would only come 750 ms after the last was asked for.
    let read_again = |release: std::sync::mpsc::Sender<()>| {
        let (parked, release_next) = menu_space::delay_one_read();
        let answered = std::time::Instant::now();
        release.send(()).unwrap();
        wait_for_read("the bar is read again", parked);
        let waited = answered.elapsed();
        assert!(
            waited < std::time::Duration::from_millis(500),
            "the bar waited {waited:?} to be read again"
        );
        release_next
    };
    // However the item moves, the strip leaves. It returns by a reading asked
    // for since, which takes nothing for granted from the ones before.
    for (own, own_goes, others, others_go) in [
        (Some(end + 100.0), Some(end + 60.0), end + 134.0, end + 94.0),
        (
            Some(end + 100.0),
            Some(end + 140.0),
            end + 134.0,
            end + 174.0,
        ),
        // The first item is another app's.
        (
            Some(end + 240.0),
            Some(end + 200.0),
            end + 100.0,
            end + 60.0,
        ),
        // They trade places.
        (
            Some(end + 100.0),
            Some(end + 240.0),
            end + 134.0,
            end + 100.0,
        ),
        // The item leaves the bar, and comes back.
        (Some(end + 100.0), None, end + 134.0, end + 134.0),
        (None, Some(end + 100.0), end + 134.0, end + 134.0),
    ] {
        settle(own, others);
        let release_stale = park("worker measured the items before the move");
        let (_, layout) = menu_space::LAST_SCAN.get().unwrap();
        menu_space::EXTRAS_START.set(Some(others_go));
        place(own_goes);
        ticked();
        assert!(!panel.isVisible(), "the strip stayed as the item moved");
        let release_fresh = read_again(release_stale);
        assert!(
            !panel.isVisible(),
            "an answer from before the move opened the strip"
        );
        assert_ne!(
            menu_space::LAST_SCAN.get().unwrap().1,
            layout,
            "the places known before the move outlived it"
        );
        release_fresh.send(()).unwrap();
        wait_for("the strip returns for where the items are now", || {
            before(own_goes, others_go)
        });
    }
    // The item trades places with one that stays. Then another grows, and all
    // of them come left: over the strip, though the item is right of where the
    // reading found it.
    settle(Some(end + 120.0), end + 20.0);
    let release_stale = park("worker measured the items before both moves");
    for (own_goes, others_go) in [(180.0, 20.0), (140.0, -20.0)] {
        menu_space::EXTRAS_START.set(Some(end + others_go));
        place(Some(end + own_goes));
        ticked();
        assert!(!panel.isVisible(), "the strip stayed as the item moved");
    }
    let release_fresh = read_again(release_stale);
    assert!(!panel.isVisible(), "the strip came back over an item");
    release_fresh.send(()).unwrap();
    wait_for("the strip returns with what fits before the item", || {
        !whole() && between(left, end - 20.0)
    });
    // An item that does not rest keeps the strip away, but not for longer.
    for step in 0..6 {
        let dx = f64::from(step % 2) * 20.0;
        menu_space::EXTRAS_START.set(Some(end + 60.0 - dx));
        place(Some(end + 160.0 - dx));
        ticked();
        assert!(!panel.isVisible(), "the strip came back mid-move");
    }
    wait_for("the strip returns once the item rests", || {
        before(Some(end + 140.0), end + 40.0)
    });
    // While an app is slow to answer, the strip stays put for one more reading,
    // and past that only as long as the bar is seen to be free next to it.
    settle(Some(end + 240.0), end + 160.0);
    let roomy = panel.frame();
    let in_place = || panel.isVisible() && panel.frame() == roomy;
    let probed_after = |since: std::time::Instant| {
        wait_for("the bar is probed next to the first item", || {
            menu_space::LAST_PROBE
                .get()
                .is_some_and(|(at, start)| at >= since && start == end + 160.0)
        });
        // By then the strip has heard what the probe found.
        ticked();
        ticked();
    };
    // Has one answer go missing, and the next one with it. `third` is what the
    // reading after those finds.
    let miss_two = |third: &dyn Fn()| {
        menu_space::EXTRAS_READABLE.set(false);
        let release = park("worker found an app that does not answer");
        let missed = std::time::Instant::now();
        let release = read_again(release);
        probed_after(missed);
        assert!(in_place(), "a slow host flashed or moved the strip");
        third();
        let missed = menu_space::TICKS.get();
        let release = read_again(release);
        assert!(
            menu_space::LAST_SCAN_TICK.get() >= missed + 2,
            "the bar was read again before the strip could have left it"
        );
        release
    };
    let answers = || {
        menu_space::EXTRAS_READABLE.set(true);
        menu_space::EXTRAS_START.set(Some(end + 200.0));
    };
    let laid_out_anew = || centered(left, end + 200.0);
    let rest = |items: &mut status_items::ProviderItems| {
        items.highlight(None);
        answers();
        menu_space::EXTRAS_START.set(Some(end + 160.0));
        wait_for("the strip rests", in_place);
    };
    // A probe that says no, or nothing at all, does not keep the strip a moment
    // longer than the second missing answer.
    for hangs in [false, true] {
        menu_space::GAP_CLEAR.set(hangs);
        let probe = hangs.then(menu_space::delay_one_probe);
        let release = miss_two(&answers);
        assert!(!panel.isVisible(), "the strip can cover an item");
        if let Some((_, answer)) = probe {
            answer.send(()).unwrap();
        }
        release.send(()).unwrap();
        wait_for("the strip returns once the host answers", laid_out_anew);
        rest(&mut items);
    }
    // One that finds the bar free does, however long the readings take, until a
    // later one finds it taken or says nothing, or the known items move.
    for ends in ["taken", "hangs", "moved"] {
        // Under an open provider, too. Once it left, it forgets its place: the
        // reading that brings it back can miss what the probe found.
        items.highlight(Some(0));
        menu_space::GAP_CLEAR.set(true);
        let moves = || menu_space::EXTRAS_START.set(Some(end + 150.0));
        let mut release = miss_two(match ends {
            "moved" => &|| {},
            _ => &answers,
        });
        if ends == "moved" {
            // From the third on, at the usual pace.
            let (scanned, _) = menu_space::LAST_SCAN.get().unwrap();
            moves();
            let (parked, next) = menu_space::delay_one_read();
            release.send(()).unwrap();
            wait_for_read("the bar is read again", parked);
            let waited = menu_space::LAST_SCAN.get().unwrap().0 - scanned;
            assert!(waited > std::time::Duration::from_millis(700), "{waited:?}");
            release = next;
        }
        let hanging = std::time::Instant::now();
        while hanging.elapsed() < std::time::Duration::from_millis(1600) {
            ticked();
            assert!(in_place(), "a slow host flashed or moved the strip");
        }
        match ends {
            "taken" => {
                let filled = std::time::Instant::now();
                menu_space::GAP_CLEAR.set(false);
                wait_for("the strip leaves once the bar fills up", || {
                    !panel.isVisible()
                });
                assert!(filled.elapsed() < std::time::Duration::from_millis(500));
                release.send(()).unwrap();
            }
            "hangs" => {
                // The time counts from when the last one began to look.
                let (probing, answer) = menu_space::delay_one_probe();
                wait_for_read("a probe takes its time", probing);
                std::thread::sleep(std::time::Duration::from_millis(400));
                let (began, _) = menu_space::LAST_PROBE.get().unwrap();
                let (probing, hanging) = menu_space::delay_one_probe();
                answer.send(()).unwrap();
                let answer = hanging;
                wait_for_read("a probe does not come back", probing);
                wait_for("the strip leaves", || !panel.isVisible());
                let stayed = began.elapsed().as_secs_f64();
                assert!((0.75..1.1).contains(&stayed), "it stayed {stayed} s");
                answer.send(()).unwrap();
                release.send(()).unwrap();
            }
            _ => {
                answers();
                release.send(()).unwrap();
                wait_for("another gap was seen free", || !panel.isVisible());
            }
        }
        wait_for(
            &format!("the strip is laid out anew: {ends}"),
            laid_out_anew,
        );
        rest(&mut items);
    }
    // A probe that finds the bar taken can know more than a reading that began
    // before it. Whichever answers first, and also with both at once, the strip
    // leaves until the bar is read anew, and forgets its place.
    for open in [false, true] {
        for first in ["probe", "both", "reading"] {
            let case = format!("open: {open}, first: {first}");
            items.highlight(open.then_some(0));
            menu_space::GAP_CLEAR.set(true);
            let release = miss_two(&answers);
            assert!(in_place(), "{case}");
            let (probing, answer) = menu_space::delay_one_probe();
            wait_for_read("the bar is probed once more", probing);
            menu_space::GAP_CLEAR.set(false);
            let (parked, next) = menu_space::delay_one_read();
            if first == "reading" {
                release.send(()).unwrap();
                wait_for_read("the reading is taken in", parked);
                let as_read = || if open { in_place() } else { laid_out_anew() };
                assert!(as_read(), "{case}");
                answer.send(()).unwrap();
                wait_for(&format!("the strip leaves: {case}"), || !panel.isVisible());
            } else {
                answer.send(()).unwrap();
                if first == "probe" {
                    wait_for(&format!("the strip leaves: {case}"), || !panel.isVisible());
                }
                release.send(()).unwrap();
                // No tick in between: the next one hears both.
                std::thread::sleep(std::time::Duration::from_millis(50));
                wait_for_read("the bar is read anew", parked);
                assert!(!panel.isVisible(), "an older reading won: {case}");
            }
            next.send(()).unwrap();
            wait_for(&format!("the strip returns: {case}"), laid_out_anew);
            rest(&mut items);
        }
    }
    // It stays if the probe found an item that the reading knows, or if the
    // reading came before the strip would have left without a probe.
    for misses in [1, 2] {
        menu_space::GAP_CLEAR.set(true);
        let nearer = || {
            menu_space::EXTRAS_READABLE.set(true);
            menu_space::EXTRAS_START.set(Some(end + 140.0));
        };
        let release = if misses == 2 {
            miss_two(&nearer)
        } else {
            menu_space::EXTRAS_READABLE.set(false);
            let release = park("worker found an app that does not answer");
            menu_space::EXTRAS_READABLE.set(true);
            read_again(release)
        };
        let (probing, answer) = menu_space::delay_one_probe();
        wait_for_read("the bar is probed once more", probing);
        menu_space::GAP_CLEAR.set(false);
        let (parked, next) = menu_space::delay_one_read();
        release.send(()).unwrap();
        wait_for_read("the reading is taken in", parked);
        answer.send(()).unwrap();
        for _ in 0..3 {
            ticked();
            assert!(panel.isVisible(), "{misses} missing answers");
        }
        next.send(()).unwrap();
        rest(&mut items);
    }
    // What a probe finds next to one item says nothing about another, not even
    // when the bar is read again at once, as after a reading that took long.
    menu_space::GAP_CLEAR.set(true);
    let release = miss_two(&answers);
    menu_space::EXTRAS_READABLE.set(false);
    menu_space::EXTRAS_START.set(Some(end + 140.0));
    let hanging = std::time::Instant::now();
    while hanging.elapsed() < std::time::Duration::from_millis(800) {
        ticked();
    }
    assert!(in_place(), "a slow host flashed or moved the strip");
    let (probing, answer) = menu_space::delay_one_probe();
    wait_for_read("the bar is probed once more", probing);
    let release = read_again(release);
    let release = read_again(release);
    assert!(panel.isVisible(), "the first missing answer took the strip");
    let (parked, next) = menu_space::delay_one_read();
    answer.send(()).unwrap();
    // No tick in between: the look must not get too old to count.
    std::thread::sleep(std::time::Duration::from_millis(30));
    release.send(()).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(30));
    ticked();
    assert!(!panel.isVisible(), "another gap was seen free");
    wait_for_read("the bar is read once more", parked);
    next.send(()).unwrap();
    rest(&mut items);
    menu_space::GAP_CLEAR.set(false);
    // For a few milliseconds after a move, the others still report the place
    // they left. Not even a refresh in between has the bar read that soon.
    let read_at_rest = |items: &mut status_items::ProviderItems, own, since| {
        wait_for("the bar is read again", || {
            items.sync(&more, &more_tips, true, Some(chart_item.clone()));
            menu_space::OWN_START.get() == Some(own)
                && menu_space::LAST_SCAN.get().unwrap().0 > since
        });
        let waited = menu_space::LAST_SCAN.get().unwrap().0 - since;
        assert!(
            (0.1..0.5).contains(&waited.as_secs_f64()),
            "the bar was read {waited:?} after it changed"
        );
    };
    settle(Some(end + 100.0), end + 134.0);
    let moving = std::time::Instant::now();
    place(Some(end + 90.0));
    read_at_rest(&mut items, end + 90.0, moving);
    // New titles are laid out in the room of the last answer, with no reading
    // in between. That room is gone once the item moved.
    for moved in [false, true] {
        settle(Some(end + 15.0), end + 49.0);
        items.sync(&wide, &more_tips, true, Some(chart_item.clone()));
        assert!(
            panel.isVisible() && !whole(),
            "longer titles leave no room for them all"
        );
        let release = park("worker parked before the titles shrink");
        if moved {
            place(Some(end + 10.0));
        }
        items.sync(&more, &more_tips, true, Some(chart_item.clone()));
        assert_eq!(
            (panel.isVisible(), whole()),
            (!moved, !moved),
            "shorter titles take the last room only while the item stays put"
        );
        release.send(()).unwrap();
    }
    // An open popover stays open meanwhile, and refreshes. The strip returns
    // to where the popover is, not to the center, even if some app does not
    // answer at first.
    for readable in [true, false] {
        settle(Some(end + 240.0), end + 100.0);
        items.highlight(Some(0));
        let anchored = panel.frame();
        menu_space::EXTRAS_READABLE.set(readable);
        menu_space::EXTRAS_START.set(Some(end + 80.0));
        place(Some(end + 220.0));
        ticked();
        assert!(!panel.isVisible(), "the strip stayed as the item moved");
        items.highlight(Some(0));
        if !readable {
            wait_for("an app does not say where its items went", || {
                menu_space::OWN_START.get() == Some(end + 220.0)
            });
            ticked();
            ticked();
            assert!(!panel.isVisible(), "the strip came back on half an answer");
            menu_space::EXTRAS_READABLE.set(true);
        }
        wait_for("the strip returns under the open popover", || {
            panel.isVisible()
        });
        assert_eq!(panel.frame(), anchored, "the strip left its popover");
        items.highlight(None);
        wait_for("the strip is centered once the popover closes", || {
            before(Some(end + 220.0), end + 80.0)
        });
    }
    // One of this app's own menus is open: AppKit runs the loop to track it.
    settle(Some(end + 240.0), end + 100.0);
    menu_space::EXTRAS_START.set(Some(end + 80.0));
    place(Some(end + 220.0));
    let tracked = std::time::Instant::now();
    while panel.isVisible() && tracked.elapsed() < std::time::Duration::from_secs(1) {
        NSRunLoop::mainRunLoop().runMode_beforeDate(
            unsafe { objc2_app_kit::NSEventTrackingRunLoopMode },
            &NSDate::dateWithTimeIntervalSinceNow(0.05),
        );
    }
    assert!(!panel.isVisible(), "the strip stayed while a menu was open");
    wait_for("the strip returns once the menu closes", || {
        before(Some(end + 220.0), end + 80.0)
    });
    // What a probe of the gap finds can be the strip itself. It leaves at once,
    // and the next probe comes when nothing can find it there anymore. So it
    // does if some app shows an item where the strip is, but not all of them.
    for taken in [true, false] {
        menu_space::GAP_TAKEN.set(taken);
        menu_space::EXTRAS_READABLE.set(taken);
        menu_space::EXTRAS_START.set(Some(panel.frame().max().x - if taken { 0.0 } else { 20.0 }));
        let release = park("worker found the gap taken");
        menu_space::GAP_TAKEN.set(false);
        menu_space::EXTRAS_READABLE.set(true);
        menu_space::EXTRAS_START.set(Some(end + 80.0));
        let answered = std::time::Instant::now();
        release.send(()).unwrap();
        wait_for("the strip leaves a taken gap", || {
            items.sync(&more, &more_tips, true, Some(chart_item.clone()));
            !panel.isVisible()
        });
        read_at_rest(&mut items, end + 220.0, answered);
        wait_for("a clear gap brings the strip back", || {
            before(Some(end + 220.0), end + 80.0)
        });
    }
    // Where there is no room for all the providers, the first ones stay, laid
    // out as if there were no others.
    let crowd: Vec<_> = ["anthropic@home", "anthropic@work", "openai", "zai"]
        .into_iter()
        .map(|id| menu_bar::Chip {
            id: id.into(),
            value: Some("42%".into()),
            ..more[0].clone()
        })
        .collect();
    let crowd_tips: Vec<_> = crowd
        .iter()
        .map(|chip| status_items::tooltip_line(chip, false))
        .collect();
    place(None);
    menu_space::EXTRAS_START.set(Some(right));
    let widths: Vec<f64> = (1..=crowd.len())
        .map(|count| {
            items.sync(
                &crowd[..count],
                &crowd_tips[..count],
                true,
                Some(chart_item.clone()),
            );
            wait_for("the first providers fit", || {
                stack.arrangedSubviews().len() >= count && centered(left, right)
            });
            panel.frame().size.width
        })
        .collect();
    // Each of those that show takes clicks over the whole height of the bar.
    let shows = |items: &status_items::ProviderItems, count: usize| {
        let frames = items.frames();
        let height = panel.frame().size.height;
        frames.iter().all(|(_, frame)| frame.size.height == height)
            && frames
                .iter()
                .map(|(id, _)| id)
                .eq(crowd[..count].iter().map(|chip| &chip.id))
    };
    for count in (0..crowd.len()).rev() {
        for room in [
            widths[count] - 1.0,
            count.checked_sub(1).map_or(1.0, |last| widths[last]),
        ] {
            menu_space::EXTRAS_START.set(Some(left + room));
            wait_for("the strip keeps the providers that fit", || {
                shows(&items, count) && (count == 0 || between(left, left + room))
            });
            let Some(last) = count.checked_sub(1) else {
                assert!(!panel.isVisible(), "an empty strip stayed on screen");
                continue;
            };
            assert_eq!(
                panel.frame().size.width,
                widths[last],
                "a provider left out must leave neither its rule nor its gap"
            );
            let (_, frame) = items.frames().pop().unwrap();
            let hit = stack
                .hitTest(NSPoint::new(
                    frame.mid().x - panel.frame().origin.x,
                    frame.size.height / 2.0,
                ))
                .and_then(|view| view.downcast::<NSButton>().ok())
                .expect("the last provider that fits takes clicks");
            assert_eq!(hit.tag(), last as isize);
        }
    }
    menu_space::EXTRAS_START.set(Some(right));
    wait_for("every provider returns with the room", || {
        shows(&items, crowd.len()) && centered(left, right)
    });
    // A rebuild meanwhile changes neither the strip an open popover hangs from,
    // nor one that waits for an app to say where its items are. That answer can
    // also be in already, for the rebuild to take it.
    let mut rebuilt = crowd.clone();
    rebuilt[3].id = "cursor".into();
    let mut pause = std::time::Duration::from_millis(50);
    let mut cases = vec![(false, true), (true, true), (false, false), (true, false)];
    while let Some(&(open, unread)) = cases.last() {
        items.sync(&crowd, &crowd_tips, true, Some(chart_item.clone()));
        menu_space::EXTRAS_START.set(Some(left + widths[2]));
        wait_for("the first three fit", || shows(&items, 3));
        let placed = panel.frame();
        items.highlight(open.then_some(0));
        let release_retry = (!open && !unread).then(|| {
            menu_space::EXTRAS_READABLE.set(false);
            let release_unread = park("worker found an app that does not answer");
            menu_space::EXTRAS_READABLE.set(true);
            read_again(release_unread)
        });
        if unread {
            menu_space::EXTRAS_READABLE.set(false);
            let release_unread = park("worker found an app that does not answer");
            menu_space::EXTRAS_READABLE.set(true);
            release_unread.send(()).unwrap();
            std::thread::sleep(pause);
        }
        let retry = unread.then(menu_space::delay_one_read);
        items.sync(&rebuilt, &crowd_tips, true, Some(chart_item.clone()));
        if let Some((asked, release)) = retry {
            // Only the rebuild itself can have asked again: nothing else ran.
            let taken = asked.recv_timeout(pause).is_ok();
            release.send(()).unwrap();
            if !taken {
                wait_for_read("the answer came after the rebuild", asked);
                pause *= 2;
                assert!(pause.as_secs() < 2, "no rebuild took the answer");
                items.highlight(None);
                continue;
            }
        }
        cases.pop();
        assert!(panel.isVisible(), "a rebuild hid the strip");
        NSRunLoop::mainRunLoop().runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(0.3));
        assert!(shows(&items, 3), "a rebuild brought back what did not fit");
        assert_eq!(panel.frame(), placed, "a rebuild widened the strip");
        if let Some(release) = release_retry {
            release.send(()).unwrap();
        }
        items.highlight(None);
    }
    // What shows can also take more room in place: longer values, a rule where
    // there was a gap, or another order. A strip that has to stay cannot reach
    // over what comes after it, not even until the bar is read again.
    let chip = |id: &str, value: &str| menu_bar::Chip {
        id: id.into(),
        value: Some(value.into()),
        ..more[0].clone()
    };
    let narrow = ["anthropic@home", "anthropic@work", "openai"].map(|id| chip(id, "4%"));
    let show = |items: &mut status_items::ProviderItems, chips: &[menu_bar::Chip]| {
        let tips: Vec<_> = chips
            .iter()
            .map(|chip| status_items::tooltip_line(chip, false))
            .collect();
        items.sync(chips, &tips, true, Some(chart_item.clone()));
    };
    let longer = ["anthropic@home", "anthropic@work", "openai"].map(|id| chip(id, "100%"));
    let ruled = ["anthropic@home", "zai", "openai"].map(|id| chip(id, "4%"));
    let reordered = ["anthropic@home", "openai", "anthropic@work"].map(|id| chip(id, "4%"));
    for (wide, open, before_camera) in [
        (&longer, true, false),
        (&longer, true, true),
        (&longer, false, false),
        (&ruled, true, false),
        (&reordered, true, false),
    ] {
        menu_space::HOUSING.set(None);
        menu_space::EXTRAS_START.set(Some(right));
        show(&mut items, &narrow[..2]);
        wait_for("two accounts fit", || {
            items.frames().len() == 2 && centered(left, right)
        });
        let edge = left + panel.frame().size.width;
        if before_camera {
            menu_space::HOUSING.set(Some((edge, right - 10.0)));
        } else {
            menu_space::EXTRAS_START.set(Some(edge));
        }
        show(&mut items, &narrow);
        wait_for("two accounts take all the room", || {
            items.frames().len() == 2 && panel.isVisible() && panel.frame().origin.x == left
        });
        items.highlight(open.then_some(0));
        let release_retry = (!open).then(|| {
            menu_space::EXTRAS_READABLE.set(false);
            let release_unread = park("worker found an app that does not answer");
            menu_space::EXTRAS_READABLE.set(true);
            read_again(release_unread)
        });
        assert_eq!(items.frames().len(), 2, "the strip has to stay");
        show(&mut items, wide);
        let until = std::time::Instant::now() + std::time::Duration::from_millis(300);
        while std::time::Instant::now() < until {
            NSRunLoop::mainRunLoop().runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(0.01));
            let ends = items.frames().into_iter().map(|(_, frame)| frame.max().x);
            let end = ends.fold(panel.frame().max().x, f64::max);
            assert!(
                !panel.isVisible() || end <= edge,
                "the strip grew {} points over what comes after it",
                end - edge
            );
        }
        if let Some(release) = release_retry {
            release.send(()).unwrap();
        }
        wait_for("the one that still fits stays", || {
            items.frames().len() == 1 && panel.frame().max().x <= edge
        });
        items.highlight(None);
    }
    menu_space::HOUSING.set(None);
    // With room for it to grow, it does so to the right of an open popover.
    menu_space::EXTRAS_START.set(Some(right));
    show(&mut items, &narrow);
    wait_for("three providers fit", || centered(left, right));
    items.highlight(Some(0));
    let placed = panel.frame();
    show(&mut items, &longer);
    wait_for("the strip makes room for longer values", || {
        panel.frame().size.width > placed.size.width
    });
    assert_eq!(panel.frame().origin, placed.origin, "the strip moved");
    assert_eq!(items.frames().len(), 3);
    // One without providers has nothing to wait for.
    items.highlight(None);
    menu_space::EXTRAS_READABLE.set(false);
    let release_unread = park("worker found an app that does not answer");
    menu_space::EXTRAS_READABLE.set(true);
    let release_retry = read_again(release_unread);
    assert!(panel.isVisible());
    show(&mut items, &[]);
    assert!(!panel.isVisible(), "an empty strip stayed on screen");
    release_retry.send(()).unwrap();
    chart_window.setFrame_display(original_chart, true);
    items.clear();
    // Providers in their own status items: where the menu bar tracks their
    // sessions, highlighting one must neither fail nor invent an open session.
    items.sync(&chips, &tips, false, None);
    NSRunLoop::mainRunLoop().runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(0.6));
    assert!(
        !panel.isVisible(),
        "dropping centering must cancel its pending display timer"
    );
    unsafe {
        workspace.postNotificationName_object(
            objc2_app_kit::NSWorkspaceScreensDidWakeNotification,
            None,
        );
    }
    assert!(
        !panel.isVisible(),
        "dropping centering must remove wake observers"
    );
    assert_eq!(items.frames().len(), 2);
    for index in 0..2 {
        items.highlight(Some(index));
        assert!(
            !items.session_open_before(index, f64::MAX),
            "no session until the menu bar begins one"
        );
        items.acknowledge(index);
    }
    items.highlight(None);
    items.clear();
    println!(
        "PASS: native hit areas and display recovery (wake, late layout, activation, live anchor, hold, cleanup)"
    );
}

#[cfg(not(target_os = "macos"))]
fn main() {
    println!("macOS AppKit test: skipped on this platform");
}
