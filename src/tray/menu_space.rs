//! The free stretch of the menu bar between the active app's menus and the
//! status items, where centered providers sit.
//!
//! Both edges come from the Accessibility API: macOS 26 draws every app's
//! status items in one system window, so the window list cannot find them.
//! An unreadable edge cannot establish new space for the overlay.

use objc2::rc::Retained;
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSApplicationPresentationOptions,
    NSRunningApplication, NSWorkspace,
};
use objc2_application_services::{AXError, AXIsProcessTrusted, AXUIElement, AXValue, AXValueType};
use objc2_core_foundation::{CFArray, CFBoolean, CFRetained, CFString, CFType, CGRect};
use objc2_foundation::MainThreadMarker;
use std::collections::HashMap;
use std::ptr::NonNull;
use std::time::{Duration, Instant};

#[path = "accessibility_prompt.rs"]
pub(crate) mod accessibility_prompt;

/// Whether this process holds the Accessibility permission.
pub fn trusted() -> bool {
    // SAFETY: a plain query with no arguments.
    unsafe { AXIsProcessTrusted() }
}

/// Guide the user through authorizing this exact running app. Called only
/// when the user turns centering on, never at launch or if already trusted.
pub fn request_access(changed: impl Fn() + 'static) {
    if trusted() {
        return;
    }
    accessibility_prompt::show(Box::new(changed));
}

/// The centered overlay follows the system presentation of the foreground app.
pub fn bar_available(mtm: MainThreadMarker) -> bool {
    let options = NSApplication::sharedApplication(mtm).currentSystemPresentationOptions();
    !options.intersects(
        NSApplicationPresentationOptions::FullScreen
            | NSApplicationPresentationOptions::HideMenuBar
            | NSApplicationPresentationOptions::AutoHideMenuBar,
    )
}

/// Where the menus shown in the menu bar end, as Accessibility reports them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MenuEnd {
    /// The right edge of the last menu that has a size, in screen points
    /// from the left.
    pub x: Option<f64>,
    /// Whether the last menu has one. Right after an app comes to the front,
    /// the menu bar can still be laying out its menus.
    pub laid_out: bool,
}

/// Some apps always leave the last menu undrawn. Trust its visible neighbor
/// after two matching readings of the same foreground layout.
pub fn stable_menu_end(
    menu: Option<MenuEnd>,
    generation: u64,
    previous: &mut Option<(u64, f64)>,
) -> Option<f64> {
    let partial = menu
        .filter(|end| !end.laid_out)
        .and_then(|end| end.x)
        .map(|x| (generation, x));
    let repeated = partial.is_some() && partial == *previous;
    *previous = partial;
    menu.filter(|end| end.laid_out || repeated)
        .and_then(|end| end.x)
}

/// An accessory app can take focus without changing whose menus are on screen.
pub fn menu_owner() -> Option<i32> {
    NSWorkspace::sharedWorkspace()
        .menuBarOwningApplication()
        .map(|app| app.processIdentifier())
        .filter(|&pid| pid != std::process::id() as i32)
}

/// Where the menu owner's menus end, or `None` without the permission or
/// when Accessibility cannot read them, as for a hung app.
pub fn app_menu_end(pid: i32, primary_width: f64) -> Option<MenuEnd> {
    if !trusted() {
        return None;
    }
    // SAFETY: any pid is accepted; a gone process makes later calls fail.
    let element = unsafe { AXUIElement::new_application(pid) };
    // SAFETY: a plain setter on a live element.
    unsafe { element.set_messaging_timeout(MENUS_TIMEOUT) };
    // A native fullscreen Space can keep the menu bar visible. AX identifies
    // the focused fullscreen window even during presentation-option changes.
    if let Some(window) = attribute(&element, "AXFocusedWindow")
        .ok()
        .and_then(|value| value.downcast::<AXUIElement>().ok())
    {
        // SAFETY: the retained AX window is live for the call.
        unsafe { window.set_messaging_timeout(MENUS_TIMEOUT) };
        if attribute(&window, "AXFullScreen")
            .ok()
            .and_then(|value| value.downcast::<CFBoolean>().ok())
            .is_some_and(|flag| flag.value())
            && frame(&window).ok().flatten().is_some_and(|rect| {
                rect.origin.x >= -1.0 && rect.origin.x < primary_width && rect.origin.y.abs() <= 1.0
            })
        {
            return None;
        }
    }
    let bar = attribute(&element, "AXMenuBar")
        .ok()?
        .downcast::<AXUIElement>()
        .ok()?;
    menu_end(
        children(&bar, MENUS_TIMEOUT)?
            .iter()
            .map(|item| frame(item)),
    )
}

/// How long Accessibility waits for each answer from an app, so a hung one
/// cannot stall the menu bar.
const MENUS_TIMEOUT: f32 = 0.25;
/// The same for asking every running app whether it has status items.
const EXTRAS_TIMEOUT: f32 = 0.1;
/// Recheck apps that exposed no extras at all without querying them every tick.
const ABSENT_EXTRAS_RECHECK: Duration = Duration::from_secs(5);

/// Where menus with these frames, left to right, end, or `None` once the app
/// stops answering. `Ok(None)` stands for a menu without a size. Only the
/// frames up to the last menu that has one, from the right, are read.
fn menu_end(
    frames: impl DoubleEndedIterator<Item = Result<Option<CGRect>, AXError>>,
) -> Option<MenuEnd> {
    let mut frames = frames.rev();
    let last = frames.next().transpose().ok()?.flatten();
    let drawn = match last {
        Some(rect) => Some(rect),
        None => frames.find_map(Result::transpose).transpose().ok()?,
    };
    Some(MenuEnd {
        x: drawn.map(|rect| rect.origin.x + rect.size.width),
        laid_out: last.is_some(),
    })
}

/// `element`'s children, asked for and then read within `timeout`, which
/// Accessibility keeps only on the element it was set on.
fn children(element: &AXUIElement, timeout: f32) -> Option<Vec<CFRetained<AXUIElement>>> {
    // SAFETY: a plain setter on a live element.
    unsafe { element.set_messaging_timeout(timeout) };
    let array = attribute(element, "AXChildren")
        .ok()?
        .downcast::<CFArray>()
        .ok()?;
    // SAFETY: an AXChildren value is an array of AXUIElements.
    let array: CFRetained<CFArray<AXUIElement>> = unsafe { CFRetained::cast_unchecked(array) };
    Some(
        array
            .iter()
            // SAFETY: a plain setter on a live element.
            .inspect(|child| unsafe {
                child.set_messaging_timeout(timeout);
            })
            .collect(),
    )
}

/// `element`'s attribute `name`, or the error Accessibility answered with.
fn attribute(element: &AXUIElement, name: &'static str) -> Result<CFRetained<CFType>, AXError> {
    let name = CFString::from_static_str(name);
    let mut value: *const CFType = std::ptr::null();
    // SAFETY: `value` is a valid out-pointer for a +1 reference.
    let error = unsafe { element.copy_attribute_value(&name, NonNull::from(&mut value)) };
    if error != AXError::Success {
        return Err(error);
    }
    // SAFETY: on success the value is a +1 reference we now own.
    NonNull::new(value.cast_mut())
        .map(|value| unsafe { CFRetained::from_raw(value) })
        .ok_or(AXError::NoValue)
}

/// `element`'s frame when Accessibility reports it drawn, or the error when
/// the frame could not be read reliably.
fn frame(element: &AXUIElement) -> Result<Option<CGRect>, AXError> {
    read_frame(attribute(element, "AXFrame"))
}

fn read_frame(attribute: Result<CFRetained<CFType>, AXError>) -> Result<Option<CGRect>, AXError> {
    let value = match attribute {
        Err(AXError::NoValue | AXError::AttributeUnsupported) => return Ok(None),
        result => result?
            .downcast::<AXValue>()
            .map_err(|_| AXError::Failure)?,
    };
    let mut rect = CGRect::default();
    // SAFETY: AXValue checks the requested type before writing into `rect`.
    let ok = unsafe { value.value(AXValueType::CGRect, NonNull::from(&mut rect).cast()) };
    ok.then_some(rect)
        .ok_or(AXError::Failure)
        .map(|rect| Some(rect).filter(on_screen))
}

/// Whether Accessibility reports `rect` as drawn. A menu that is not, such as
/// an accessory app's or one the menu bar has yet to lay out, sits at the
/// bar's bottom-left corner, less than a point wide or tall.
fn on_screen(rect: &CGRect) -> bool {
    rect.size.width >= 1.0 && rect.size.height >= 1.0
}

/// Last evidence for one running process. A timeout cannot turn an item
/// observed further left into free space. Confirm its removal on a second scan.
#[derive(Clone, Copy, Default)]
struct AppExtras {
    boundary: StatusBoundary,
    retry_after: Option<Instant>,
    confirming_removal: bool,
    failures: u8,
    timeouts: u8,
    refused: bool,
}

#[derive(Clone, Copy)]
enum ExtrasRead {
    Absent,
    Complete(Option<f64>),
    Incomplete(Option<f64>),
    BarTimeout,
    BarRefused,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum StatusBoundary {
    #[default]
    Unread,
    Partial(f64),
    Empty,
    Located(f64),
}

#[derive(Debug, PartialEq)]
pub struct UnreadStatusItems {
    pub known_start: Option<f64>,
}

fn status_boundary(
    boundaries: impl IntoIterator<Item = StatusBoundary>,
) -> Result<Option<f64>, UnreadStatusItems> {
    let mut unread = false;
    let mut known_start: Option<f64> = None;
    for boundary in boundaries {
        let start = match boundary {
            StatusBoundary::Unread => {
                unread = true;
                None
            }
            StatusBoundary::Partial(x) => {
                unread = true;
                Some(x)
            }
            StatusBoundary::Empty => None,
            StatusBoundary::Located(x) => Some(x),
        };
        if let Some(x) = start {
            known_start = Some(known_start.map_or(x, |left| left.min(x)));
        }
    }
    if unread {
        Err(UnreadStatusItems { known_start })
    } else {
        Ok(known_start)
    }
}

// Keep the probes outside the panel even on the next scan. Start beyond
// the hit target padding of the first known item.
const PROBE_STEP: f64 = 12.0;
const PROBE_COUNT: u8 = 5;
/// Timeouts in a row before a host counts as stalled.
const STALLED_AFTER: u8 = 3;

/// A process can finish launching yet never answer AXExtrasMenuBar, or refuse
/// it, as a headless Chrome does. Only bypass those failures when the system
/// independently confirms a gap before a known item. An item located before
/// its host went silent still counts, but can have moved: it needs the same
/// gap. `own_start` is this app's own icon, which the scan skips but the hit
/// test sees. Never cache that confirmation across scans.
fn checked_status_boundary<'a>(
    apps: impl IntoIterator<Item = &'a AppExtras>,
    own_start: Option<f64>,
    clear_gap: impl FnOnce(f64) -> bool,
) -> Result<Option<f64>, UnreadStatusItems> {
    let mut stalled = false;
    let known_start = status_boundary(apps.into_iter().filter_map(|app| {
        let bypassed = app.silent() && app.boundary == StatusBoundary::Unread;
        let located = matches!(app.boundary, StatusBoundary::Located(_));
        stalled |= bypassed || (app.silent() && located);
        (!bypassed).then_some(app.boundary)
    }))?;
    if !stalled {
        return Ok(known_start);
    }
    let margin = PROBE_STEP * f64::from(PROBE_COUNT);
    match known_start.map(|x| own_start.map_or(x, |own| own.min(x))) {
        Some(x) if x > margin && clear_gap(x) => Ok(Some(x - margin)),
        _ => Err(UnreadStatusItems { known_start }),
    }
}

/// The system-wide hit test sees status items in front of the owner's
/// menu bar. Only the menu bar itself counts as unused background.
fn clear_menu_gap(owner: i32, right: f64, height: f64) -> bool {
    // SAFETY: any pid is accepted; a gone process fails the attribute read.
    let app = unsafe { AXUIElement::new_application(owner) };
    // SAFETY: a plain setter on a live element.
    unsafe { app.set_messaging_timeout(MENUS_TIMEOUT) };
    let Some(bar) = attribute(&app, "AXMenuBar")
        .ok()
        .and_then(|value| value.downcast::<AXUIElement>().ok())
    else {
        return false;
    };
    // SAFETY: the system-wide element takes no arguments.
    let system = unsafe { AXUIElement::new_system_wide() };
    // WHY: a probe over a hung app's item waits three seconds otherwise. Set on
    // this element, the timeout is the default of the whole process; the other
    // elements this module reads all carry their own.
    // SAFETY: a plain setter on a live element.
    unsafe { system.set_messaging_timeout(MENUS_TIMEOUT) };
    (1..=PROBE_COUNT).all(|i| {
        let x = right - PROBE_STEP * f64::from(i);
        let mut hit: *const AXUIElement = std::ptr::null();
        // SAFETY: hit is a valid out-pointer for a +1 reference.
        let error = unsafe {
            system.copy_element_at_position(
                x as f32,
                (height / 2.0) as f32,
                NonNull::from(&mut hit),
            )
        };
        if error != AXError::Success {
            return false;
        }
        NonNull::new(hit.cast_mut()).is_some_and(|ptr| {
            // SAFETY: on success we own the returned reference.
            let hit = unsafe { CFRetained::from_raw(ptr) };
            hit == bar
        })
    })
}

impl AppExtras {
    /// Whether the host no longer says where its items are.
    fn silent(&self) -> bool {
        self.refused || self.timeouts >= STALLED_AFTER
    }

    fn update(&mut self, read: ExtrasRead, now: Instant) {
        let absent = matches!(read, ExtrasRead::Absent);
        match read {
            // A timeout is not an answer: the host that refused still does.
            ExtrasRead::BarTimeout => self.timeouts = self.timeouts.saturating_add(1),
            _ => {
                self.timeouts = 0;
                self.refused = matches!(read, ExtrasRead::BarRefused);
            }
        }
        let (observed, complete) = match read {
            ExtrasRead::Absent => (None, true),
            ExtrasRead::Complete(left) => (left, true),
            ExtrasRead::Incomplete(left) => (left, false),
            ExtrasRead::BarTimeout | ExtrasRead::BarRefused => (None, false),
        };
        let located = matches!(self.boundary, StatusBoundary::Located(_));
        let saw_item = located || matches!(self.boundary, StatusBoundary::Partial(_));
        if complete && saw_item && observed.is_none() && !self.confirming_removal {
            self.confirming_removal = true;
            self.retry_after = None;
            return;
        }
        self.confirming_removal = false;
        if complete {
            self.failures = 0;
            self.boundary = observed.map_or(StatusBoundary::Empty, StatusBoundary::Located);
            // An existing but offscreen item can reappear as soon as the menus
            // change. Only a host without extras uses the slower discovery cadence.
            self.retry_after = absent.then(|| now + ABSENT_EXTRAS_RECHECK);
        } else {
            self.boundary = match self.boundary {
                StatusBoundary::Located(left) => {
                    StatusBoundary::Located(observed.map_or(left, |x| left.min(x)))
                }
                StatusBoundary::Partial(left) => {
                    StatusBoundary::Partial(observed.map_or(left, |x| left.min(x)))
                }
                _ => observed.map_or(StatusBoundary::Unread, StatusBoundary::Partial),
            };
            // A refusal comes back at once: only hosts that keep the scan
            // waiting, or answer in part, end up on the slower pace.
            self.failures = match read {
                ExtrasRead::BarRefused => 0,
                _ => self.failures.saturating_add(1),
            };
            self.retry_after = (self.failures > 2).then(|| now + Duration::from_secs(5));
        }
    }
}

#[derive(Default)]
pub struct StatusItems {
    apps: HashMap<Retained<NSRunningApplication>, AppExtras>,
    display_epoch: u64,
    menu_owner: Option<i32>,
}

impl StatusItems {
    fn select_display(&mut self, display_epoch: u64) {
        if self.display_epoch != display_epoch {
            self.apps.clear();
            self.display_epoch = display_epoch;
        }
    }

    pub fn start(
        &mut self,
        display_epoch: u64,
        owner: i32,
        bar_width: f64,
        bar_height: f64,
        own_start: Option<f64>,
    ) -> Result<Option<f64>, UnreadStatusItems> {
        self.select_display(display_epoch);
        let owner_changed = self.menu_owner.replace(owner) != Some(owner);
        let me = std::process::id() as i32;
        let previous = std::mem::take(&mut self.apps);
        for app in NSWorkspace::sharedWorkspace().runningApplications().iter() {
            let pid = app.processIdentifier();
            // NSWorkspace also lists XPC services and system helpers that
            // never launch an NSApplication. Wait for AppKit's launch
            // notification before treating a process as a status-item host.
            if pid == me
                || app.activationPolicy() == NSApplicationActivationPolicy::Prohibited
                || !app.isFinishedLaunching()
            {
                continue;
            }
            // NSRunningApplication equality distinguishes a reused PID.
            let mut extras = previous.get(&app).copied().unwrap_or_default();
            if (owner_changed && pid == owner)
                || extras.retry_after.is_none_or(|time| Instant::now() >= time)
            {
                let read = app_extras(pid, bar_width, bar_height);
                extras.update(read, Instant::now());
            }
            if !app.isTerminated() {
                self.apps.insert(app, extras);
            }
        }
        checked_status_boundary(self.apps.values(), own_start, |right| {
            clear_menu_gap(owner, right, bar_height)
        })
    }
}

fn app_extras(pid: i32, bar_width: f64, bar_height: f64) -> ExtrasRead {
    // SAFETY: any pid is accepted; a gone process makes later calls fail.
    let element = unsafe { AXUIElement::new_application(pid) };
    // SAFETY: a plain setter on a live element.
    unsafe { element.set_messaging_timeout(EXTRAS_TIMEOUT) };
    let extras = match attribute(&element, "AXExtrasMenuBar") {
        Ok(value) => value.downcast::<AXUIElement>().ok(),
        Err(error) => return unread_bar(error),
    };
    let Some(children) = extras.and_then(|bar| children(&bar, EXTRAS_TIMEOUT)) else {
        return ExtrasRead::Incomplete(None);
    };
    if children.is_empty() {
        return ExtrasRead::Absent;
    }
    let (left, complete) = leftmost(
        children.iter().map(|item| frame(item)),
        bar_width,
        bar_height,
    );
    if complete {
        ExtrasRead::Complete(left)
    } else {
        ExtrasRead::Incomplete(left)
    }
}

fn unread_bar(error: AXError) -> ExtrasRead {
    match error {
        AXError::NoValue | AXError::AttributeUnsupported => ExtrasRead::Absent,
        AXError::CannotComplete => ExtrasRead::BarTimeout,
        AXError::APIDisabled => ExtrasRead::BarRefused,
        _ => ExtrasRead::Incomplete(None),
    }
}

/// A partial scan still supplies a tighter boundary when an earlier item was
/// observed before the timeout.
fn leftmost(
    frames: impl Iterator<Item = Result<Option<CGRect>, AXError>>,
    bar_width: f64,
    bar_height: f64,
) -> (Option<f64>, bool) {
    let mut left: Option<f64> = None;
    for rect in frames {
        match rect {
            Err(_) => return (left, false),
            Ok(Some(rect))
                if (0.0..bar_width).contains(&rect.origin.x)
                    && (0.0..bar_height).contains(&rect.origin.y) =>
            {
                left = Some(left.map_or(rect.origin.x, |x| x.min(rect.origin.x)));
            }
            _ => {}
        }
    }
    (left, true)
}

/// The camera housing divides a notched display's menu bar in two.
pub fn free_span(left: f64, right: f64, housing: Option<(f64, f64)>) -> (f64, f64) {
    if let Some((start, end)) = housing {
        let before = right.min(start);
        let after = left.max(end);
        if before.floor() - left.ceil() >= right.floor() - after.ceil() {
            (left, before)
        } else {
            (after, right)
        }
    } else {
        (left, right)
    }
}

pub fn camera_housing(screen: &objc2_app_kit::NSScreen) -> Option<(f64, f64)> {
    if !objc2::available!(macos = 12.0) {
        return None;
    }
    let before = screen.auxiliaryTopLeftArea();
    let after = screen.auxiliaryTopRightArea();
    (before.size.width > 0.0 && after.size.width > 0.0).then(|| (before.max().x, after.origin.x))
}

/// Return the centered origin only if the whole strip fits on this display.
pub fn centered_x(width: f64, left: f64, right: f64) -> Option<f64> {
    // NSPanel aligns the origin to whole screen points, including on Retina.
    let left = left.ceil();
    let right = right.floor();
    (width > 0.0 && right - left >= width).then(|| (left + (right - left - width) / 2.0).floor())
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2_core_foundation::{CGPoint, CGSize};

    fn rect(x: f64, y: f64, width: f64, height: f64) -> CGRect {
        CGRect::new(CGPoint::new(x, y), CGSize::new(width, height))
    }

    #[test]
    fn a_menu_without_a_size_is_not_on_screen() {
        // A menu the menu bar has not drawn and ChatGPT's Help menu, as
        // macOS 27 reports them.
        assert!(!on_screen(&rect(0.0, 30.0, 0.0, 0.0)));
        assert!(on_screen(&rect(323.0, 0.0, 49.0, 30.0)));
        assert!(!on_screen(&rect(-1.0, 30.0, 1.0, 0.0)));
    }

    #[test]
    fn the_menus_are_laid_out_once_the_last_one_is() {
        let apple = Ok(Some(rect(10.0, 0.0, 34.0, 30.0)));
        let help = Ok(Some(rect(323.0, 0.0, 49.0, 30.0)));
        let hidden = Ok(None);
        let end = |x, laid_out| Some(MenuEnd { x, laid_out });
        // ChatGPT's menus while the menu bar redrew the first ones.
        assert_eq!(
            menu_end([apple, hidden, hidden, help].into_iter()),
            end(Some(372.0), true)
        );
        // Those of an app that has just come to the front, or has none yet.
        assert_eq!(menu_end([hidden, hidden].into_iter()), end(None, false));
        assert_eq!(menu_end(std::iter::empty()), end(None, false));
        // Only the first ones laid out: where they end is not the end yet.
        assert_eq!(
            menu_end([apple, hidden].into_iter()),
            end(Some(44.0), false)
        );
    }

    #[test]
    fn menus_of_an_app_that_stops_answering_have_no_end() {
        let apple = Ok(Some(rect(10.0, 0.0, 34.0, 30.0)));
        let timeout = Err(AXError::CannotComplete);
        assert_eq!(menu_end([apple, timeout].into_iter()), None);
        assert_eq!(menu_end([timeout, Ok(None)].into_iter()), None);
        // A menu left of the last one is not read once that has a size.
        assert_eq!(
            menu_end([timeout, apple].into_iter()),
            Some(MenuEnd {
                x: Some(44.0),
                laid_out: true
            })
        );
    }

    #[test]
    fn partial_menu_end_must_repeat_in_the_same_generation() {
        let mut previous = None;
        let partial = |x| {
            Some(MenuEnd {
                x: Some(x),
                laid_out: false,
            })
        };
        assert_eq!(stable_menu_end(partial(42.0), 0, &mut previous), None);
        assert_eq!(stable_menu_end(partial(80.0), 0, &mut previous), None);
        assert_eq!(stable_menu_end(partial(80.0), 1, &mut previous), None);
        assert_eq!(stable_menu_end(partial(80.0), 1, &mut previous), Some(80.0));
        assert_eq!(stable_menu_end(None, 1, &mut previous), None);
        assert_eq!(stable_menu_end(partial(80.0), 1, &mut previous), None);
    }

    #[test]
    fn status_items_not_drawn_do_not_hide_the_next_ones() {
        let item = |x| Ok(Some(rect(x, 0.0, 24.0, 30.0)));
        let hidden = Ok(None);
        assert_eq!(
            leftmost(
                [item(1200.0), hidden, item(1100.0)].into_iter(),
                2000.0,
                30.0
            ),
            (Some(1100.0), true)
        );
        // Items outside the menu bar do not count.
        let below = Ok(Some(rect(900.0, 40.0, 24.0, 30.0)));
        assert_eq!(
            leftmost([item(1200.0), below].into_iter(), 2000.0, 30.0),
            (Some(1200.0), true)
        );
        // Once the app stops answering, the items read so far count.
        let timeout = Err(AXError::CannotComplete);
        assert_eq!(
            leftmost(
                [item(1200.0), timeout, item(1100.0)].into_iter(),
                2000.0,
                30.0
            ),
            (Some(1200.0), false)
        );
        assert_eq!(
            leftmost(
                [item(-80.0), item(2200.0), item(1200.0)].into_iter(),
                2000.0,
                30.0
            ),
            (Some(1200.0), true)
        );
        assert_eq!(leftmost([hidden].into_iter(), 2000.0, 30.0), (None, true));
    }

    #[test]
    fn existing_offscreen_extras_remain_due_on_the_next_measurement() {
        let mut app = AppExtras::default();
        let now = Instant::now();
        app.update(ExtrasRead::Complete(None), now);
        assert!(
            app.retry_after.is_none(),
            "offscreen extras can reappear without an app relaunch"
        );
        app.update(
            ExtrasRead::Complete(Some(820.0)),
            now + Duration::from_millis(750),
        );
        assert_eq!(status_boundary([app.boundary]), Ok(Some(820.0)));
    }

    #[test]
    fn structural_absence_is_rechecked_on_the_slower_discovery_cadence() {
        let now = Instant::now();
        let mut app = AppExtras::default();
        app.update(ExtrasRead::Absent, now);
        assert_eq!(app.boundary, StatusBoundary::Empty);
        assert_eq!(app.retry_after, Some(now + ABSENT_EXTRAS_RECHECK));
        assert!(app.retry_after.unwrap() > now + Duration::from_millis(750));

        app.update(
            ExtrasRead::Complete(Some(820.0)),
            now + ABSENT_EXTRAS_RECHECK,
        );
        assert_eq!(app.boundary, StatusBoundary::Located(820.0));
        assert_eq!(app.retry_after, None);
    }

    #[test]
    fn stalled_host_needs_a_measured_neighbor_and_a_live_clear_gap() {
        let now = Instant::now();
        let mut host = AppExtras::default();
        let mut neighbor = AppExtras::default();
        neighbor.update(ExtrasRead::Complete(Some(1250.0)), now);
        let unread = Err(UnreadStatusItems {
            known_start: Some(1250.0),
        });
        for _ in 0..2 {
            host.update(ExtrasRead::BarTimeout, now);
            assert_eq!(
                checked_status_boundary([&neighbor, &host], None, |_| panic!()),
                unread
            );
        }
        host.update(ExtrasRead::BarTimeout, now);
        assert_eq!(
            checked_status_boundary([&host], None, |_| panic!()),
            Err(UnreadStatusItems { known_start: None })
        );
        assert_eq!(
            checked_status_boundary([&neighbor, &host], None, |x| x == 1250.0),
            Ok(Some(1190.0))
        );
        assert_eq!(
            checked_status_boundary([&neighbor, &host], None, |_| false),
            unread
        );
        let other = AppExtras::default();
        assert_eq!(
            checked_status_boundary([&neighbor, &host, &other], None, |_| panic!()),
            unread
        );
        host.update(ExtrasRead::Complete(Some(900.0)), now);
        assert_eq!(
            checked_status_boundary([&neighbor, &host], None, |_| panic!()),
            Ok(Some(900.0))
        );
    }

    #[test]
    fn the_gap_is_probed_before_this_apps_own_icon() {
        let now = Instant::now();
        let mut host = AppExtras::default();
        let mut neighbor = AppExtras::default();
        neighbor.update(ExtrasRead::Complete(Some(1690.0)), now);
        for _ in 0..3 {
            host.update(ExtrasRead::BarTimeout, now);
        }
        // The icon sits next to the leftmost item of another app.
        let own_icon = 1656.0..1692.0;
        let clear = |right: f64| {
            (1..=PROBE_COUNT).all(|i| !own_icon.contains(&(right - PROBE_STEP * f64::from(i))))
        };
        assert_eq!(
            checked_status_boundary([&neighbor, &host], Some(1656.0), clear),
            Ok(Some(1596.0))
        );
        // An icon further right leaves the other app's item as the edge.
        assert_eq!(
            checked_status_boundary([&neighbor, &host], Some(1800.0), |x| x == 1690.0),
            Ok(Some(1630.0))
        );
        // Blocked space or no measured neighbor still hides the strip.
        assert_eq!(
            checked_status_boundary([&neighbor, &host], Some(1656.0), |_| false),
            Err(UnreadStatusItems {
                known_start: Some(1690.0)
            })
        );
        assert_eq!(
            checked_status_boundary([&host], Some(1656.0), |_| panic!()),
            Err(UnreadStatusItems { known_start: None })
        );
    }

    #[test]
    fn a_host_that_refuses_accessibility_needs_the_same_clear_gap() {
        let now = Instant::now();
        let mut host = AppExtras::default();
        let mut neighbor = AppExtras::default();
        neighbor.update(ExtrasRead::Complete(Some(1250.0)), now);
        host.update(unread_bar(AXError::APIDisabled), now);
        assert_eq!(
            checked_status_boundary([&neighbor, &host], None, |x| x == 1250.0),
            Ok(Some(1190.0))
        );
        assert!(checked_status_boundary([&neighbor, &host], None, |_| false).is_err());
        // An item seen before the refusal still limits the strip, but it can
        // have moved since: the gap is confirmed from there.
        host.update(ExtrasRead::Complete(Some(900.0)), now);
        host.update(unread_bar(AXError::APIDisabled), now);
        assert_eq!(
            checked_status_boundary([&neighbor, &host], None, |x| x == 900.0),
            Ok(Some(840.0))
        );
        assert_eq!(
            checked_status_boundary([&neighbor, &host], None, |_| false),
            Err(UnreadStatusItems {
                known_start: Some(900.0)
            })
        );
        // Any other error says nothing about the host.
        let mut other = AppExtras::default();
        other.update(unread_bar(AXError::Failure), now);
        assert!(checked_status_boundary([&neighbor, &other], None, |_| panic!()).is_err());
    }

    #[test]
    fn stalled_host_never_releases_partial_or_previously_located_items() {
        let now = Instant::now();
        let mut host = AppExtras::default();
        let mut neighbor = AppExtras::default();
        neighbor.update(ExtrasRead::Complete(Some(1250.0)), now);
        for _ in 0..2 {
            host.update(ExtrasRead::BarTimeout, now);
        }
        host.update(ExtrasRead::Incomplete(None), now);
        host.update(ExtrasRead::BarTimeout, now);
        assert!(checked_status_boundary([&neighbor, &host], None, |_| panic!()).is_err());
        host.update(ExtrasRead::Incomplete(Some(910.0)), now);
        for _ in 0..3 {
            host.update(ExtrasRead::BarTimeout, now);
        }
        assert_eq!(
            checked_status_boundary([&neighbor, &host], None, |_| panic!()),
            Err(UnreadStatusItems {
                known_start: Some(910.0)
            })
        );
        // A located item survives a passing timeout as it was. Once the host
        // stalls, it still limits the strip but has to be confirmed.
        host.update(ExtrasRead::Complete(Some(900.0)), now);
        for _ in 0..2 {
            host.update(ExtrasRead::BarTimeout, now);
            assert_eq!(host.retry_after, None, "a stall shows on the next scans");
            assert_eq!(
                checked_status_boundary([&neighbor, &host], None, |_| panic!()),
                Ok(Some(900.0))
            );
        }
        host.update(ExtrasRead::BarTimeout, now);
        assert!(host.retry_after.is_some());
        assert_eq!(
            checked_status_boundary([&neighbor, &host], None, |x| x == 900.0),
            Ok(Some(840.0))
        );
        assert_eq!(
            checked_status_boundary([&neighbor, &host], None, |_| false),
            Err(UnreadStatusItems {
                known_start: Some(900.0)
            })
        );
    }

    #[test]
    fn a_refusal_stands_until_the_host_answers() {
        let now = Instant::now();
        let mut host = AppExtras::default();
        let mut neighbor = AppExtras::default();
        neighbor.update(ExtrasRead::Complete(Some(1250.0)), now);
        let (refused, timeout) = (ExtrasRead::BarRefused, ExtrasRead::BarTimeout);
        for read in [refused, timeout, timeout, refused, timeout] {
            host.update(read, now);
            assert_eq!(
                checked_status_boundary([&neighbor, &host], None, |x| x == 1250.0),
                Ok(Some(1190.0))
            );
            // Every scan still needs its own confirmed gap.
            assert!(checked_status_boundary([&neighbor, &host], None, |_| false).is_err());
        }
        // An answer ends it: from here on only three timeouts in a row count.
        for answer in [ExtrasRead::Complete(None), ExtrasRead::Incomplete(None)] {
            host.update(refused, now);
            host.update(answer, now);
            for _ in 0..2 {
                host.update(timeout, now);
                assert!(checked_status_boundary([&neighbor, &host], None, |_| panic!()).is_err());
            }
            host.update(timeout, now);
            assert!(checked_status_boundary([&neighbor, &host], None, |_| true).is_ok());
        }
    }

    #[test]
    fn refusals_never_slow_down_the_next_partial_answer() {
        let now = Instant::now();
        let mut host = AppExtras::default();
        for _ in 0..4 {
            host.update(ExtrasRead::BarRefused, now);
            assert_eq!(host.retry_after, None);
        }
        for _ in 0..2 {
            host.update(ExtrasRead::Incomplete(None), now);
            assert_eq!(host.retry_after, None);
        }
        // A host that keeps answering in part does reach the slower pace, and
        // so does one that hangs after a refusal.
        host.update(ExtrasRead::Incomplete(None), now);
        assert!(host.retry_after.is_some());
        host.update(ExtrasRead::BarRefused, now);
        assert_eq!(host.retry_after, None);
        for _ in 0..3 {
            host.update(ExtrasRead::BarTimeout, now);
        }
        assert!(host.retry_after.is_some());
    }

    #[test]
    fn a_first_timeout_cannot_establish_free_space() {
        let now = Instant::now();
        let mut app = AppExtras::default();
        let neighbor = StatusBoundary::Located(1250.0);
        for observed in [None, Some(1100.0)] {
            app.update(ExtrasRead::Incomplete(observed), now);
            assert_eq!(
                status_boundary([neighbor, app.boundary]),
                Err(UnreadStatusItems {
                    known_start: Some(observed.unwrap_or(1250.0))
                })
            );
        }
        app.update(ExtrasRead::Complete(None), now);
        assert_eq!(
            status_boundary([neighbor, app.boundary]),
            Err(UnreadStatusItems {
                known_start: Some(1100.0)
            })
        );
        assert_eq!(app.retry_after, None);
        app.update(ExtrasRead::Complete(None), now);
        assert_eq!(status_boundary([app.boundary]), Ok(None));
        assert_eq!(status_boundary([neighbor, app.boundary]), Ok(Some(1250.0)));
        app.update(ExtrasRead::Incomplete(None), now);
        assert_eq!(
            status_boundary([app.boundary]),
            Err(UnreadStatusItems { known_start: None })
        );
        app.update(ExtrasRead::Complete(Some(820.0)), now);
        assert_eq!(status_boundary([neighbor, app.boundary]), Ok(Some(820.0)));
    }

    #[test]
    fn incomplete_status_read_cannot_expand_available_space() {
        let now = Instant::now();
        let mut app = AppExtras::default();
        app.update(ExtrasRead::Complete(Some(750.0)), now);
        for observed in [None, Some(1250.0)] {
            app.update(ExtrasRead::Incomplete(observed), now);
            assert_eq!(app.boundary, StatusBoundary::Located(750.0));
        }
        app.update(ExtrasRead::Incomplete(Some(730.0)), now);
        assert_eq!(app.boundary, StatusBoundary::Located(730.0));
        let (left, complete) = leftmost(
            [read_frame(Err(AXError::InvalidUIElement))].into_iter(),
            2000.0,
            30.0,
        );
        assert!(!complete);
        app.update(ExtrasRead::Incomplete(left), now);
        assert_eq!(app.boundary, StatusBoundary::Located(730.0));
        app.update(ExtrasRead::Absent, now);
        assert_eq!(app.boundary, StatusBoundary::Located(730.0));
        assert_eq!(app.retry_after, None);
        app.update(ExtrasRead::Absent, now);
        assert_eq!(app.boundary, StatusBoundary::Empty);
    }

    #[test]
    fn a_new_display_discards_the_previous_status_positions() {
        let mut cache = StatusItems::default();
        let app = NSRunningApplication::currentApplication();
        cache.apps.insert(
            app.clone(),
            AppExtras {
                boundary: StatusBoundary::Located(750.0),
                ..Default::default()
            },
        );
        cache.select_display(0);
        assert_eq!(
            cache.apps.get(&app).unwrap().boundary,
            StatusBoundary::Located(750.0)
        );
        cache.select_display(1);
        assert!(cache.apps.is_empty());
    }

    #[test]
    fn the_camera_housing_splits_only_the_usable_interval() {
        assert_eq!(
            free_span(100.0, 1000.0, Some((450.0, 520.0))),
            (520.0, 1000.0)
        );
        assert_eq!(
            free_span(100.0, 700.0, Some((450.0, 520.0))),
            (100.0, 450.0)
        );
        assert_eq!(
            free_span(550.0, 700.0, Some((450.0, 520.0))),
            (550.0, 700.0)
        );
        let (left, right) = free_span(0.1, 300.0, Some((100.9, 200.0)));
        assert_eq!(centered_x(100.0, left, right), Some(200.0));
    }

    #[test]
    fn the_strip_centers_only_when_it_fits() {
        assert_eq!(centered_x(100.0, 200.0, 1600.0), Some(850.0));
        assert_eq!(centered_x(100.0, 200.0, 300.0), Some(200.0));
        assert_eq!(centered_x(330.0, 150.0, 2435.0), Some(1127.0));
        assert_eq!(centered_x(100.0, 200.0, 299.0), None);
        assert_eq!(centered_x(100.0, 500.0, 300.0), None);
        assert_eq!(centered_x(0.0, 200.0, 300.0), None);
    }
}
