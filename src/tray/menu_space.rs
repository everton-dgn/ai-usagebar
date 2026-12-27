//! The free stretch of the menu bar between the active app's menus and the
//! status items, where centered providers sit.
//!
//! Both edges come from the Accessibility API: macOS 26 draws every app's
//! status items in one system window, so the window list cannot find them.
//! An unreadable edge cannot establish new space for the overlay.

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{DefinedClass, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSApplicationPresentationOptions,
    NSRunningApplication, NSWorkspace,
};
use objc2_application_services::{AXError, AXIsProcessTrusted, AXUIElement, AXValue, AXValueType};
use objc2_core_foundation::{CFArray, CFBoolean, CFRetained, CFString, CFType, CGRect};
use objc2_foundation::{
    MainThreadMarker, NSKeyValueObservingOptions, NSObject, NSObjectNSKeyValueObserverRegistration,
    NSString, ns_string,
};
use std::cell::Cell;
use std::collections::HashMap;
use std::ffi::c_void;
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

/// Whether the menu bar shows, and whose menus. The system takes about a
/// millisecond to tell each, so the answer holds until `BarWatch` reports a
/// change. In case one goes unreported, it does not hold for long.
#[derive(Default)]
pub struct BarState {
    answer: Cell<Option<(Instant, bool, Option<i32>)>>,
    expired: Cell<bool>,
}

const BAR_STATE_RECHECK: Duration = Duration::from_millis(750);

impl BarState {
    pub fn get(&self, ask: impl FnOnce() -> (bool, Option<i32>)) -> (bool, Option<i32>) {
        // Before asking: the answer can miss a change reported meanwhile.
        if !self.expired.take()
            && let Some((asked, available, owner)) = self.answer.get()
            && asked.elapsed() < BAR_STATE_RECHECK
        {
            return (available, owner);
        }
        let (available, owner) = ask();
        self.answer.set(Some((Instant::now(), available, owner)));
        (available, owner)
    }

    pub fn expire(&self) {
        self.expired.set(true);
    }
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements and this class does not
    // implement Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "AiubBarObserver"]
    #[ivars = Box<dyn Fn()>]
    struct BarObserver;

    impl BarObserver {
        #[unsafe(method(observeValueForKeyPath:ofObject:change:context:))]
        fn observe(
            &self,
            _key: Option<&NSString>,
            _object: Option<&AnyObject>,
            _change: Option<&AnyObject>,
            _context: *mut c_void,
        ) {
            // AppKit reports on the main thread, where what this calls lives.
            if MainThreadMarker::new().is_some() {
                (self.ivars())();
            }
        }
    }
);

/// Calls back when another app takes the menu bar over, and when the one in
/// front hides or shows it.
pub struct BarWatch {
    observer: Retained<BarObserver>,
    observed: Observed,
}

type Observed = [(Retained<NSObject>, &'static NSString); 2];

impl BarWatch {
    pub fn new(mtm: MainThreadMarker, changed: impl Fn() + 'static) -> Self {
        let app = NSApplication::sharedApplication(mtm);
        let observed = [
            (
                Retained::into_super(Retained::into_super(app)),
                ns_string!("currentSystemPresentationOptions"),
            ),
            (
                Retained::into_super(NSWorkspace::sharedWorkspace()),
                ns_string!("menuBarOwningApplication"),
            ),
        ];
        Self::over(mtm, observed, changed)
    }

    pub fn over(mtm: MainThreadMarker, observed: Observed, changed: impl Fn() + 'static) -> Self {
        let observer = BarObserver::alloc(mtm).set_ivars(Box::new(changed));
        // SAFETY: NSObject's init takes no arguments and returns the object.
        let observer: Retained<BarObserver> = unsafe { msg_send![super(observer), init] };
        for (object, key) in &observed {
            // SAFETY: the observer handles any key, and outlives the observation
            // that `drop` ends.
            unsafe {
                object.addObserver_forKeyPath_options_context(
                    &observer,
                    key,
                    NSKeyValueObservingOptions::empty(),
                    std::ptr::null_mut(),
                );
            }
        }
        Self { observer, observed }
    }
}

impl Drop for BarWatch {
    fn drop(&mut self) {
        for (object, key) in &self.observed {
            // SAFETY: `over` registered this observer for this key.
            unsafe { object.removeObserver_forKeyPath(&self.observer, key) };
        }
    }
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
/// How long an app may take to launch. A process that has not by then is most
/// likely a helper that never will, and moves to that slower recheck too.
const LAUNCH_WINDOW: Duration = Duration::from_secs(30);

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
    elements(element, "AXChildren", timeout)
}

/// How many children `element` has.
fn count(element: &AXUIElement) -> Option<usize> {
    let name = CFString::from_static_str("AXChildren");
    let mut count = 0;
    // SAFETY: `count` is a valid out-pointer for an integer.
    let error = unsafe { element.attribute_value_count(&name, NonNull::from(&mut count)) };
    (error == AXError::Success)
        .then(|| usize::try_from(count).ok())
        .flatten()
}

/// The elements in `element`'s attribute `name`, each to answer within `timeout`.
fn elements(
    element: &AXUIElement,
    name: &'static str,
    timeout: f32,
) -> Option<Vec<CFRetained<AXUIElement>>> {
    let array = attribute(element, name).ok()?.downcast::<CFArray>().ok()?;
    // SAFETY: AXChildren and AXWindows are arrays of AXUIElements.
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
    /// When the process started, as a later one can be given the same pid.
    born: u64,
    boundary: StatusBoundary,
    retry_after: Option<Instant>,
    confirming_removal: bool,
    /// Answers in a row, other than refusals, that left items out.
    failures: u8,
    refused: bool,
    unlaunched_since: Option<Instant>,
}

#[derive(Clone, Copy)]
enum ExtrasRead {
    Unlaunched,
    Absent,
    Complete(Option<f64>),
    Incomplete(Option<f64>),
    Refused,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum StatusBoundary {
    #[default]
    Unread,
    Partial(f64),
    Empty,
    Located(f64),
}

/// Why a scan cannot tell where the status items start.
#[derive(Debug, PartialEq)]
pub enum UnreadStatusItems {
    /// Some app did not say where its items are. The others start here.
    Partial(Option<f64>),
    /// The bar does not look free right before the first known item, where the
    /// items of an app that went silent can be.
    Taken,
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
        Err(UnreadStatusItems::Partial(known_start))
    } else {
        Ok(known_start)
    }
}

// Keep the probes outside the panel even on the next scan. Start beyond
// the hit target padding of the first known item.
const PROBE_STEP: f64 = 12.0;
const PROBE_COUNT: u8 = 5;
/// Answers in a row without all the items before a host counts as stalled.
const STALLED_AFTER: u8 = 3;

/// A process can finish launching yet never say where its items are, or refuse
/// to, as a headless Chrome does. Only bypass those failures when the system
/// independently confirms a gap before a known item. What such a host did show
/// still counts, but can have moved, or have others next to it: it needs the
/// same gap. `own_start` is this app's own icon, which the scan skips but the
/// hit test sees. Never cache that confirmation across scans.
fn checked_status_boundary<'a>(
    apps: impl IntoIterator<Item = &'a AppExtras>,
    own_start: Option<f64>,
    clear_gap: impl FnOnce(f64) -> bool,
) -> Result<Option<f64>, UnreadStatusItems> {
    let mut silent = false;
    let boundary = status_boundary(apps.into_iter().filter_map(|app| {
        silent |= app.silent();
        match app.boundary {
            StatusBoundary::Unread if app.silent() => None,
            StatusBoundary::Partial(x) if app.silent() => Some(StatusBoundary::Located(x)),
            known => Some(known),
        }
    }));
    let known_start = match boundary {
        Ok(x) | Err(UnreadStatusItems::Partial(x)) if silent => x,
        _ => return boundary,
    };
    let margin = PROBE_STEP * f64::from(PROBE_COUNT);
    match known_start.map(|x| own_start.map_or(x, |own| own.min(x))) {
        Some(x) if x > margin && clear_gap(x) => boundary.map(|_| Some(x - margin)),
        Some(_) => Err(UnreadStatusItems::Taken),
        None => Err(UnreadStatusItems::Partial(None)),
    }
}

/// The system-wide hit test sees status items in front of the owner's
/// menu bar. Only the menu bar itself counts as unused background.
pub fn clear_menu_gap(owner: i32, right: f64, height: f64) -> bool {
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
        self.refused || self.failures >= STALLED_AFTER
    }

    /// Some app has a new item. One that answered to have none can be it, and need
    /// not wait for its next turn.
    fn may_have_one_now(&mut self) {
        if self.boundary == StatusBoundary::Empty {
            self.retry_after = None;
        }
    }

    /// The items moved. A host that was not answering still is not, and asking
    /// it again would only keep the scan waiting.
    fn forget_place(&mut self) {
        self.boundary = StatusBoundary::Unread;
        self.retry_after = self.retry_after.filter(|_| self.silent());
    }

    fn update(&mut self, read: ExtrasRead, now: Instant) {
        self.unlaunched_since = match read {
            ExtrasRead::Unlaunched => self.unlaunched_since.or(Some(now)),
            _ => None,
        };
        let hosts_nothing = matches!(read, ExtrasRead::Absent)
            || self
                .unlaunched_since
                .is_some_and(|since| now >= since + LAUNCH_WINDOW);
        let (observed, complete) = match read {
            ExtrasRead::Unlaunched | ExtrasRead::Absent => (None, true),
            ExtrasRead::Complete(left) => (left, true),
            ExtrasRead::Incomplete(left) => (left, false),
            ExtrasRead::Refused => (None, false),
        };
        // Only a whole answer ends a silence. A refusal comes back at once: just
        // the hosts that keep the scan waiting, or answer in part, slow down.
        (self.refused, self.failures) = match read {
            _ if complete => (false, 0),
            ExtrasRead::Refused => (true, 0),
            _ => (self.refused, self.failures.saturating_add(1)),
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
            self.boundary = observed.map_or(StatusBoundary::Empty, StatusBoundary::Located);
            // An existing but offscreen item can reappear as soon as the menus
            // change. Only a host without extras uses the slower discovery cadence.
            self.retry_after = hosts_nothing.then(|| now + ABSENT_EXTRAS_RECHECK);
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
            self.retry_after =
                (self.failures >= STALLED_AFTER).then(|| now + Duration::from_secs(5));
        }
    }
}

/// What a scan asks the system. Tests answer in its place.
trait Bar {
    /// How many apps are running.
    fn running(&self) -> usize;
    /// The pid of each one. AppKit builds the list anew on every call and then
    /// looks each app up again, which costs more than reading the bar.
    fn pids(&self) -> Vec<i32>;
    /// When the app started, or `None` once it quit.
    fn born(&self, pid: i32) -> Option<u64>;
    /// Whether it is an app that finished launching.
    fn launched(&self, pid: i32) -> bool;
    fn extras(&self, pid: i32) -> ExtrasRead;
    /// How many status items the system draws, or `None` when it does not say.
    fn drawn(&self) -> Option<usize>;
    /// Whether the bar is empty right before `right`.
    fn clear_gap(&self, right: f64) -> bool;
}

struct MenuBar {
    owner: i32,
    width: f64,
    height: f64,
}

fn running_app(pid: i32) -> Option<Retained<NSRunningApplication>> {
    NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
}

impl Bar for MenuBar {
    fn running(&self) -> usize {
        NSWorkspace::sharedWorkspace().runningApplications().len()
    }

    fn pids(&self) -> Vec<i32> {
        NSWorkspace::sharedWorkspace()
            .runningApplications()
            .iter()
            .map(|app| app.processIdentifier())
            .collect()
    }

    fn born(&self, pid: i32) -> Option<u64> {
        running_app(pid)?;
        // SAFETY: all of its fields are integers, for which zeros are valid.
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of_val(&info) as i32;
        // SAFETY: the call writes no more than `size` bytes into `info`.
        let read = unsafe {
            libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size)
        };
        // macOS says nothing about the few that run as another user.
        Some(if read == size {
            info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec
        } else {
            0
        })
    }

    fn launched(&self, pid: i32) -> bool {
        running_app(pid).is_some_and(|app| {
            app.activationPolicy() != NSApplicationActivationPolicy::Prohibited
                && app.isFinishedLaunching()
        })
    }

    fn extras(&self, pid: i32) -> ExtrasRead {
        app_extras(pid, self.width, self.height)
    }

    fn drawn(&self) -> Option<usize> {
        drawn_items()
    }

    fn clear_gap(&self, right: f64) -> bool {
        clear_menu_gap(self.owner, right, self.height)
    }
}

#[derive(Default)]
pub struct StatusItems {
    apps: HashMap<i32, AppExtras>,
    display_epoch: u64,
    menu_owner: Option<i32>,
    /// How many items the system drew when it last said.
    drawn: Option<usize>,
}

impl StatusItems {
    fn select_display(&mut self, display_epoch: u64) {
        if self.display_epoch != display_epoch {
            self.apps.values_mut().for_each(AppExtras::forget_place);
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
        let bar = MenuBar {
            owner,
            width: bar_width,
            height: bar_height,
        };
        self.scan(&bar, owner, own_start)
    }

    fn scan(
        &mut self,
        bar: &impl Bar,
        owner: i32,
        own_start: Option<f64>,
    ) -> Result<Option<f64>, UnreadStatusItems> {
        let owner_changed = self.menu_owner.replace(owner) != Some(owner);
        let me = std::process::id() as i32;
        // INVARIANT: without the apps that quit, the known ones are all listed.
        // As many of them as the list has means there is nobody new.
        self.apps
            .retain(|&pid, known| bar.born(pid) == Some(known.born));
        if self.apps.len() != bar.running() {
            let mut known = std::mem::take(&mut self.apps);
            let new = |pid| AppExtras {
                born: bar.born(pid).unwrap_or_default(),
                ..Default::default()
            };
            self.apps = bar
                .pids()
                .into_iter()
                .map(|pid| (pid, known.remove(&pid).unwrap_or_else(|| new(pid))))
                .collect();
        }
        // Before the apps: an item that comes up meanwhile counts next time.
        if let Some(drawn) = bar.drawn()
            && let Some(before) = self.drawn.replace(drawn)
            && drawn > before
        {
            self.apps.values_mut().for_each(AppExtras::may_have_one_now);
        }
        for (&pid, extras) in &mut self.apps {
            if (owner_changed && pid == owner)
                || extras.retry_after.is_none_or(|time| Instant::now() >= time)
            {
                // NSWorkspace also lists XPC services and system helpers that
                // never launch an NSApplication. Wait for AppKit's launch
                // notification before treating a process as a status-item host.
                let located = matches!(extras.boundary, StatusBoundary::Located(_));
                let read = if located || (pid != me && bar.launched(pid)) {
                    bar.extras(pid)
                } else {
                    ExtrasRead::Unlaunched
                };
                extras.update(read, Instant::now());
            }
        }
        // One that did not answer may have quit since, also while the scan was
        // still reading the others.
        self.apps.retain(|&pid, extras| {
            (extras.failures == 0 && !extras.refused) || bar.born(pid) == Some(extras.born)
        });
        checked_status_boundary(self.apps.values(), own_start, |right| bar.clear_gap(right))
    }
}

/// One process draws every app's status items as of macOS 27. It alone is asked,
/// and only for a count, which takes about a millisecond and has a new item
/// within a tenth of a second.
fn drawn_items() -> Option<usize> {
    let id = ns_string!("com.apple.MenuBarAgent");
    let agents = NSRunningApplication::runningApplicationsWithBundleIdentifier(id);
    let pid = agents.firstObject()?.processIdentifier();
    // SAFETY: any pid is accepted; a gone process makes later calls fail.
    let agent = unsafe { AXUIElement::new_application(pid) };
    // SAFETY: a plain setter on a live element.
    unsafe { agent.set_messaging_timeout(EXTRAS_TIMEOUT) };
    let windows = elements(&agent, "AXWindows", EXTRAS_TIMEOUT)?;
    // One for each display, with an item for each app's.
    windows.iter().map(|window| count(window)).sum()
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
        AXError::APIDisabled => ExtrasRead::Refused,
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
    use std::cell::{Cell, RefCell};

    fn rect(x: f64, y: f64, width: f64, height: f64) -> CGRect {
        CGRect::new(CGPoint::new(x, y), CGSize::new(width, height))
    }

    #[test]
    fn the_state_of_the_bar_holds_until_it_expires() {
        let state = BarState::default();
        let ask = |owner| state.get(|| (true, Some(owner)));
        let age = |millis| {
            let (asked, available, owner) = state.answer.get().unwrap();
            let asked = asked - Duration::from_millis(millis);
            state.answer.set(Some((asked, available, owner)));
        };
        assert_eq!(ask(1), (true, Some(1)));
        assert_eq!(ask(2), (true, Some(1)), "nothing changed since");
        state.expire();
        assert_eq!(ask(2), (true, Some(2)), "a change was reported");
        age(650);
        assert_eq!(ask(3), (true, Some(2)), "it held for too short");
        age(100);
        assert_eq!(ask(3), (true, Some(3)), "a change went unreported");
        state.expire();
        let meanwhile = state.get(|| {
            state.expire();
            (true, Some(4))
        });
        assert_eq!(meanwhile, (true, Some(4)));
        assert_eq!(ask(5), (true, Some(5)), "the answer missed a change");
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
        let unread = Err(UnreadStatusItems::Partial(Some(1250.0)));
        for _ in 0..2 {
            host.update(ExtrasRead::Incomplete(None), now);
            assert_eq!(
                checked_status_boundary([&neighbor, &host], None, |_| panic!()),
                unread
            );
        }
        host.update(ExtrasRead::Incomplete(None), now);
        assert_eq!(
            checked_status_boundary([&host], None, |_| panic!()),
            Err(UnreadStatusItems::Partial(None))
        );
        assert_eq!(
            checked_status_boundary([&neighbor, &host], None, |x| x == 1250.0),
            Ok(Some(1190.0))
        );
        assert_eq!(
            checked_status_boundary([&neighbor, &host], None, |_| false),
            Err(UnreadStatusItems::Taken)
        );
        let other = AppExtras::default();
        assert_eq!(
            checked_status_boundary([&neighbor, &host, &other], None, |x| x == 1250.0),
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
            host.update(ExtrasRead::Incomplete(None), now);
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
            Err(UnreadStatusItems::Taken)
        );
        assert_eq!(
            checked_status_boundary([&host], Some(1656.0), |_| panic!()),
            Err(UnreadStatusItems::Partial(None))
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
            Err(UnreadStatusItems::Taken)
        );
        // Any other error has to repeat before it says as much.
        let mut other = AppExtras::default();
        other.update(unread_bar(AXError::Failure), now);
        assert!(checked_status_boundary([&neighbor, &other], None, |_| panic!()).is_err());
    }

    #[test]
    fn a_stalled_host_never_releases_the_items_it_showed() {
        let now = Instant::now();
        let mut host = AppExtras::default();
        let mut neighbor = AppExtras::default();
        neighbor.update(ExtrasRead::Complete(Some(1250.0)), now);
        // It only ever showed some. The others can be right before those.
        for observed in [Some(910.0), None] {
            host.update(ExtrasRead::Incomplete(observed), now);
            assert_eq!(
                checked_status_boundary([&neighbor, &host], None, |_| panic!()),
                Err(UnreadStatusItems::Partial(Some(910.0)))
            );
        }
        host.update(ExtrasRead::Incomplete(None), now);
        assert_eq!(
            checked_status_boundary([&neighbor, &host], None, |x| x == 910.0),
            Ok(Some(850.0))
        );
        assert_eq!(
            checked_status_boundary([&neighbor, &host], None, |_| false),
            Err(UnreadStatusItems::Taken)
        );
        // A located item survives a passing failure as it was. Once the host
        // stalls, it still limits the strip but has to be confirmed.
        host.update(ExtrasRead::Complete(Some(900.0)), now);
        for _ in 0..2 {
            host.update(ExtrasRead::Incomplete(None), now);
            assert_eq!(host.retry_after, None, "a stall shows on the next scans");
            assert_eq!(
                checked_status_boundary([&neighbor, &host], None, |_| panic!()),
                Ok(Some(900.0))
            );
        }
        // Answers that leave its items out do not vouch for the old position.
        for observed in [None, Some(950.0), None] {
            host.update(ExtrasRead::Incomplete(observed), now);
            assert!(host.retry_after.is_some());
            assert_eq!(
                checked_status_boundary([&neighbor, &host], None, |x| x == 900.0),
                Ok(Some(840.0))
            );
            assert_eq!(
                checked_status_boundary([&neighbor, &host], None, |_| false),
                Err(UnreadStatusItems::Taken)
            );
            // Nor does another that fails in the same scan make up for the gap.
            let mut other = AppExtras::default();
            other.update(ExtrasRead::Incomplete(None), now);
            assert_eq!(
                checked_status_boundary([&neighbor, &host, &other], None, |_| false),
                Err(UnreadStatusItems::Taken)
            );
            assert_eq!(
                checked_status_boundary([&neighbor, &host, &other], None, |x| x == 900.0),
                Err(UnreadStatusItems::Partial(Some(900.0)))
            );
        }
        host.update(ExtrasRead::Complete(Some(950.0)), now);
        assert_eq!(
            checked_status_boundary([&neighbor, &host], None, |_| panic!()),
            Ok(Some(950.0))
        );
    }

    #[test]
    fn a_refusal_stands_until_the_host_answers() {
        let now = Instant::now();
        let mut host = AppExtras::default();
        let mut neighbor = AppExtras::default();
        neighbor.update(ExtrasRead::Complete(Some(1250.0)), now);
        let (refused, unread) = (ExtrasRead::Refused, ExtrasRead::Incomplete(None));
        for read in [refused, unread, unread, refused, unread] {
            host.update(read, now);
            assert_eq!(
                checked_status_boundary([&neighbor, &host], None, |x| x == 1250.0),
                Ok(Some(1190.0))
            );
            // Every scan still needs its own confirmed gap.
            assert!(checked_status_boundary([&neighbor, &host], None, |_| false).is_err());
        }
        // An answer ends it: from here on only three failures in a row count.
        host.update(ExtrasRead::Complete(None), now);
        for _ in 0..2 {
            host.update(unread, now);
            assert!(checked_status_boundary([&neighbor, &host], None, |_| panic!()).is_err());
        }
        host.update(unread, now);
        assert!(checked_status_boundary([&neighbor, &host], None, |_| true).is_ok());
    }

    #[test]
    fn refusals_never_slow_down_the_next_partial_answer() {
        let now = Instant::now();
        let mut host = AppExtras::default();
        for _ in 0..4 {
            host.update(ExtrasRead::Refused, now);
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
        host.update(ExtrasRead::Refused, now);
        assert_eq!(host.retry_after, None);
        for _ in 0..3 {
            host.update(ExtrasRead::Incomplete(None), now);
        }
        assert!(host.retry_after.is_some());
    }

    #[derive(Default)]
    struct FakeBar {
        apps: RefCell<Vec<(i32, ExtrasRead)>>,
        launching: Cell<Option<i32>>,
        /// The app that quits once the scan has read this many.
        quits: Cell<Option<(i32, usize)>>,
        /// The app that was given the pid of one that quit.
        reused: Cell<Option<i32>>,
        asked: RefCell<Vec<i32>>,
        listings: Cell<u8>,
        probed: Cell<Option<f64>>,
        drawn: Cell<Option<usize>>,
    }

    impl FakeBar {
        fn asked(&self) -> Vec<i32> {
            let mut pids = self.asked.take();
            pids.sort();
            pids
        }
    }

    impl Bar for FakeBar {
        fn running(&self) -> usize {
            self.apps.borrow().len()
        }

        fn pids(&self) -> Vec<i32> {
            self.listings.set(self.listings.get() + 1);
            self.apps.borrow().iter().map(|app| app.0).collect()
        }

        fn born(&self, pid: i32) -> Option<u64> {
            let runs = self.apps.borrow().iter().any(|app| app.0 == pid);
            runs.then(|| u64::from(self.reused.get() == Some(pid)))
        }

        fn launched(&self, pid: i32) -> bool {
            self.launching.get() != Some(pid)
        }

        fn extras(&self, pid: i32) -> ExtrasRead {
            self.asked.borrow_mut().push(pid);
            let read = self
                .apps
                .borrow()
                .iter()
                .find(|app| app.0 == pid)
                .unwrap()
                .1;
            if let Some((quits, after)) = self.quits.get()
                && self.asked.borrow().len() == after
            {
                self.apps.borrow_mut().retain(|app| app.0 != quits);
            }
            read
        }

        fn drawn(&self) -> Option<usize> {
            self.drawn.get()
        }

        fn clear_gap(&self, right: f64) -> bool {
            self.probed.set(Some(right));
            true
        }
    }

    #[test]
    fn a_scan_lists_the_running_apps_only_when_they_change() {
        let item = |x| ExtrasRead::Complete(Some(x));
        let bar = FakeBar::default();
        let mut items = StatusItems::default();
        bar.apps.replace(vec![
            (1, item(1250.0)),
            (2, ExtrasRead::Absent),
            (3, ExtrasRead::Complete(None)),
        ]);
        assert_eq!(items.scan(&bar, 9, None), Ok(Some(1250.0)));
        assert_eq!((bar.asked(), bar.listings.get()), (vec![1, 2, 3], 1));
        // Only an app without a bar of its own waits for the slower cadence.
        assert_eq!(items.scan(&bar, 9, None), Ok(Some(1250.0)));
        assert_eq!((bar.asked(), bar.listings.get()), (vec![1, 3], 1));
        // A new app is read at once, also when another one quit meanwhile.
        bar.apps.borrow_mut().push((4, item(1100.0)));
        assert_eq!(items.scan(&bar, 9, None), Ok(Some(1100.0)));
        assert_eq!((bar.asked(), bar.listings.get()), (vec![1, 3, 4], 2));
        bar.apps.borrow_mut()[3] = (5, item(1000.0));
        assert_eq!(items.scan(&bar, 9, None), Ok(Some(1000.0)));
        assert_eq!((bar.asked(), bar.listings.get()), (vec![1, 3, 5], 3));
        // One that quits takes its items along, with nobody to list.
        bar.apps.borrow_mut().pop();
        assert_eq!(items.scan(&bar, 9, None), Ok(Some(1250.0)));
        assert_eq!(bar.listings.get(), 3);
        // The app whose menus came to the front is read again right away.
        bar.asked();
        items.scan(&bar, 2, None).unwrap();
        assert_eq!(bar.asked(), [1, 2, 3]);
    }

    #[test]
    fn a_new_item_has_the_apps_without_one_read_at_once() {
        let item = |x| ExtrasRead::Complete(Some(x));
        let (absent, hung) = (ExtrasRead::Absent, ExtrasRead::Incomplete(None));
        let bar = FakeBar::default();
        let mut items = StatusItems::default();
        let mut scan = |drawn, second, third| {
            bar.drawn.set(drawn);
            bar.apps
                .replace(vec![(1, item(1250.0)), (2, second), (3, third)]);
            (items.scan(&bar, 9, None), bar.asked())
        };
        // The first count says nothing about what is new.
        assert_eq!(
            scan(Some(4), absent, hung),
            (Err(UnreadStatusItems::Partial(Some(1250.0))), vec![1, 2, 3])
        );
        let free = || Ok(Some(1190.0));
        assert_eq!(scan(Some(4), absent, hung).1, [1, 3]);
        assert_eq!(scan(Some(4), absent, hung), (free(), vec![1, 3]));
        // Neither does one that shrank or stayed, nor no answer at all.
        for drawn in [Some(3), Some(3), None, Some(3), None] {
            assert_eq!(scan(drawn, item(1100.0), hung), (free(), vec![1]));
        }
        // An app that hangs would only keep the scan waiting.
        assert_eq!(
            scan(Some(4), item(1100.0), hung),
            (Ok(Some(1040.0)), vec![1, 2])
        );
    }

    #[test]
    fn a_new_item_of_another_app_costs_one_more_look() {
        let bar = FakeBar::default();
        let mut items = StatusItems::default();
        bar.apps.replace(vec![
            (1, ExtrasRead::Complete(Some(1250.0))),
            (2, ExtrasRead::Absent),
        ]);
        for (drawn, asked) in [(4, vec![1, 2]), (5, vec![1, 2]), (5, vec![1])] {
            bar.drawn.set(Some(drawn));
            assert_eq!(items.scan(&bar, 9, None), Ok(Some(1250.0)));
            assert_eq!(bar.asked(), asked, "{drawn} items");
        }
    }

    #[test]
    fn an_app_is_read_on_the_first_scan_after_it_launches() {
        let bar = FakeBar::default();
        let mut items = StatusItems::default();
        bar.apps.replace(vec![
            (1, ExtrasRead::Complete(Some(1250.0))),
            (2, ExtrasRead::Complete(Some(1000.0))),
        ]);
        bar.launching.set(Some(2));
        for _ in 0..2 {
            assert_eq!(items.scan(&bar, 9, None), Ok(Some(1250.0)));
            assert_eq!(bar.asked(), [1], "nobody asks an app still launching");
        }
        bar.launching.set(None);
        assert_eq!(items.scan(&bar, 9, None), Ok(Some(1000.0)));
        // One that never launches ends up on the slower cadence.
        let now = Instant::now();
        let mut helper = AppExtras::default();
        helper.update(ExtrasRead::Unlaunched, now);
        assert_eq!(helper.boundary, StatusBoundary::Empty);
        assert_eq!(helper.retry_after, None);
        let later = now + LAUNCH_WINDOW;
        helper.update(ExtrasRead::Unlaunched, later);
        assert_eq!(helper.retry_after, Some(later + ABSENT_EXTRAS_RECHECK));
    }

    #[test]
    fn an_app_that_can_have_items_again_is_read_at_once() {
        let now = Instant::now();
        let mut app = AppExtras::default();
        app.update(ExtrasRead::Complete(None), now);
        // An app that only works in the background for a while, long after it
        // launched, is like one still launching.
        let later = now + LAUNCH_WINDOW * 2;
        app.update(ExtrasRead::Unlaunched, later);
        assert_eq!(app.retry_after, None);
        app.update(ExtrasRead::Complete(None), later + LAUNCH_WINDOW);
        app.update(ExtrasRead::Unlaunched, later + LAUNCH_WINDOW);
        assert_eq!(app.retry_after, None);
    }

    #[test]
    fn an_app_given_the_pid_of_another_is_read_at_once() {
        let bar = FakeBar::default();
        let mut items = StatusItems::default();
        bar.apps.replace(vec![
            (1, ExtrasRead::Complete(Some(1250.0))),
            (2, ExtrasRead::Absent),
        ]);
        assert_eq!(items.scan(&bar, 1, None), Ok(Some(1250.0)));
        bar.apps.borrow_mut()[1].1 = ExtrasRead::Complete(Some(840.0));
        bar.reused.set(Some(2));
        assert_eq!(items.scan(&bar, 1, None), Ok(Some(840.0)));
        assert_eq!((bar.asked(), bar.listings.get()), (vec![1, 1, 2, 2], 2));
        items.scan(&bar, 1, None).unwrap();
        assert_eq!(bar.listings.get(), 2);
    }

    #[test]
    fn an_app_that_quits_during_the_scan_leaves_nothing_unread() {
        // The apps are read in no particular order: in some rounds this one
        // quits as it answers, and in the others while another one is read.
        for read in [ExtrasRead::Incomplete(None), ExtrasRead::Refused] {
            let mut last = [0; 2];
            for round in 0..64 {
                let bar = FakeBar::default();
                let item = ExtrasRead::Complete(Some(1250.0));
                bar.apps.replace(vec![(1, item), (2, read), (3, item)]);
                bar.quits.set(Some((2, 3)));
                let scan = StatusItems::default().scan(&bar, 9, None);
                assert_eq!(scan, Ok(Some(1250.0)), "round {round}");
                assert_eq!(bar.probed.get(), None);
                last[usize::from(bar.asked.borrow().last() == Some(&2))] += 1;
            }
            assert!(last.iter().all(|&rounds| rounds > 0), "{last:?}");
        }
    }

    #[test]
    fn a_scan_probes_the_gap_before_this_apps_icon() {
        let bar = FakeBar::default();
        bar.apps.replace(vec![
            (1, ExtrasRead::Complete(Some(1690.0))),
            (2, ExtrasRead::Refused),
        ]);
        let mut items = StatusItems::default();
        assert_eq!(items.scan(&bar, 9, Some(1656.0)), Ok(Some(1596.0)));
        assert_eq!(bar.probed.get(), Some(1656.0));
        assert_eq!(items.scan(&bar, 9, None), Ok(Some(1630.0)));
        assert_eq!(bar.probed.get(), Some(1690.0));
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
                Err(UnreadStatusItems::Partial(Some(observed.unwrap_or(1250.0))))
            );
        }
        app.update(ExtrasRead::Complete(None), now);
        assert_eq!(
            status_boundary([neighbor, app.boundary]),
            Err(UnreadStatusItems::Partial(Some(1100.0)))
        );
        assert_eq!(app.retry_after, None);
        app.update(ExtrasRead::Complete(None), now);
        assert_eq!(status_boundary([app.boundary]), Ok(None));
        assert_eq!(status_boundary([neighbor, app.boundary]), Ok(Some(1250.0)));
        app.update(ExtrasRead::Incomplete(None), now);
        assert_eq!(
            status_boundary([app.boundary]),
            Err(UnreadStatusItems::Partial(None))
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
        cache.apps.insert(
            42,
            AppExtras {
                boundary: StatusBoundary::Located(750.0),
                ..Default::default()
            },
        );
        cache.select_display(0);
        assert_eq!(
            cache.apps.get(&42).unwrap().boundary,
            StatusBoundary::Located(750.0)
        );
        cache.select_display(1);
        assert_eq!(
            cache.apps.get(&42).unwrap().boundary,
            StatusBoundary::Unread
        );
    }

    #[test]
    fn an_app_that_goes_silent_as_the_items_move_has_no_known_place() {
        let bar = FakeBar::default();
        let mut items = StatusItems::default();
        let neighbor = (1, ExtrasRead::Complete(Some(960.0)));
        bar.apps
            .replace(vec![neighbor, (2, ExtrasRead::Complete(Some(860.0)))]);
        assert_eq!(items.scan(&bar, 9, None), Ok(Some(860.0)));
        bar.apps
            .replace(vec![neighbor, (2, ExtrasRead::Incomplete(None))]);
        // A passing failure keeps the last answer, until something moves.
        assert_eq!(items.scan(&bar, 9, None), Ok(Some(860.0)));
        items.select_display(1);
        assert_eq!(
            items.scan(&bar, 9, None),
            Err(UnreadStatusItems::Partial(Some(960.0)))
        );
        assert_eq!(bar.probed.get(), None);
        assert_eq!(items.scan(&bar, 9, None), Ok(Some(900.0)));
        assert_eq!(bar.probed.get(), Some(960.0));
    }

    #[test]
    fn an_app_that_answers_in_part_after_a_move_does_not_block_the_bar() {
        let bar = FakeBar::default();
        let mut items = StatusItems::default();
        let neighbor = (1, ExtrasRead::Complete(Some(980.0)));
        bar.apps
            .replace(vec![neighbor, (2, ExtrasRead::Complete(Some(900.0)))]);
        assert_eq!(items.scan(&bar, 9, None), Ok(Some(900.0)));
        items.select_display(1);
        bar.apps
            .replace(vec![neighbor, (2, ExtrasRead::Incomplete(Some(940.0)))]);
        for _ in 0..2 {
            assert_eq!(
                items.scan(&bar, 9, None),
                Err(UnreadStatusItems::Partial(Some(940.0)))
            );
        }
        assert_eq!(items.scan(&bar, 9, None), Ok(Some(880.0)));
        assert_eq!(bar.probed.get(), Some(940.0));
    }

    #[test]
    fn a_silent_app_stays_so_as_the_items_move() {
        for (silent, asked_again) in [
            (ExtrasRead::Incomplete(None), vec![1, 3]),
            // A refusal comes back at once.
            (ExtrasRead::Refused, vec![1, 2, 3]),
        ] {
            let bar = FakeBar::default();
            let mut items = StatusItems::default();
            let item = |x| ExtrasRead::Complete(Some(x));
            let others = |x| [(1, item(x)), (3, ExtrasRead::Absent)];
            bar.apps
                .replace([&others(960.0)[..], &[(2, item(860.0))]].concat());
            assert_eq!(items.scan(&bar, 9, None), Ok(Some(860.0)));
            bar.apps
                .replace([&others(960.0)[..], &[(2, silent)]].concat());
            for _ in 0..3 {
                let _ = items.scan(&bar, 9, None);
            }
            assert_eq!(bar.probed.get(), Some(860.0));
            bar.asked();
            // The strip does not wait for three more failures, nor counts on the
            // place where the app was. One that had no items may have them now.
            items.select_display(1);
            bar.apps
                .replace([&others(980.0)[..], &[(2, silent)]].concat());
            assert_eq!(items.scan(&bar, 9, None), Ok(Some(920.0)));
            assert_eq!(bar.probed.get(), Some(980.0));
            assert_eq!(bar.asked(), asked_again);
        }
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
