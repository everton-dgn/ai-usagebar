//! The centered providers' panel: a borderless window over the free stretch
//! of the menu bar, measured again as apps come to the front.

use block2::RcBlock;
use objc2::MainThreadOnly;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2_app_kit::{
    NSApplicationDidChangeScreenParametersNotification, NSBackingStoreType, NSColor,
    NSLayoutAttribute, NSPanel, NSRunningApplication, NSScreen, NSStackView, NSStatusBar,
    NSStatusItem, NSStatusWindowLevel, NSUserInterfaceLayoutOrientation,
    NSWindowCollectionBehavior, NSWindowStyleMask, NSWorkspace,
    NSWorkspaceActiveSpaceDidChangeNotification, NSWorkspaceApplicationKey,
    NSWorkspaceDidActivateApplicationNotification, NSWorkspaceDidTerminateApplicationNotification,
    NSWorkspaceDidWakeNotification, NSWorkspaceScreensDidWakeNotification,
};
use objc2_foundation::{
    MainThreadMarker, NSDefaultRunLoopMode, NSNotification, NSNotificationCenter, NSObjectProtocol,
    NSOperationQueue, NSPoint, NSRect, NSRunLoop, NSSize, NSTimer,
};
use std::cell::{Cell, RefCell};
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use super::menu_space;

/// The centered row's gap between two accounts, and around a rule.
pub(super) const CENTER_ACCOUNT_GAP: f64 = 20.0;
const CENTER_RULE_GAP: f64 = 28.0;
/// Room a centered button keeps on each side of its content, where the
/// highlight of an open item shows; taken back out of the row's spacing.
pub(super) const CENTER_ROOM: f64 = 6.0;
/// AppKit checks presentation changes cheaply on its own run loop. AX queries
/// can time out in other processes, so one worker samples the two edges.
const TICK: f64 = 0.15;
const SAMPLE_INTERVAL: Duration = Duration::from_millis(750);

struct Edges {
    generation: u64,
    chart: Option<f64>,
    reading: EdgeReading,
}

enum EdgeReading {
    Measured(f64, Option<f64>),
    ExtrasUnread(f64, Option<f64>),
    Unavailable,
}

/// The free stretch of the bar as one reading found it, and where this app's
/// own icon was then.
#[derive(Clone, Copy)]
struct Room {
    left: f64,
    extras: Option<f64>,
    chart: Option<f64>,
}

impl Room {
    /// Where the room ends with the icon now at `chart`. When an item to its
    /// right grows, the icon and the items before it move left together, so
    /// the limit moves as far as the icon did. An icon that went right says
    /// nothing about the others: the old limit stands.
    fn right(&self, chart: Option<f64>) -> Option<f64> {
        let shift = self
            .chart
            .zip(chart)
            .map_or(0.0, |(then, now)| (then - now).max(0.0));
        self.chart
            .into_iter()
            .chain(self.extras)
            .map(|x| x - shift)
            .chain(chart)
            .reduce(f64::min)
    }
}

struct Measurement {
    generation: u64,
    display_epoch: u64,
    owner: i32,
    width: f64,
    height: f64,
    chart: Option<f64>,
}

struct Placement {
    panel: Retained<NSPanel>,
    stack: Retained<NSStackView>,
    chart: RefCell<Option<Retained<NSStatusItem>>>,
    held: Cell<bool>,
    generation: Cell<u64>,
    display_epoch: Cell<u64>,
    menu_owner: Cell<Option<i32>>,
    room: Cell<Option<Room>>,
    extras_retry_until: Cell<Option<Instant>>,
    requests: Sender<Measurement>,
    replies: Receiver<Edges>,
    pending: Cell<bool>,
    last_request: Cell<Option<Instant>>,
    available: Cell<bool>,
    quick_retries: Cell<u8>,
}

pub(super) struct CenterBar {
    placement: Rc<Placement>,
    timer: Retained<NSTimer>,
    observers: Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>,
}

impl CenterBar {
    pub(super) fn new(mtm: MainThreadMarker) -> Self {
        let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
            NSPanel::alloc(mtm),
            NSRect::ZERO,
            NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel,
            NSBackingStoreType::Buffered,
            false,
        );
        // SAFETY: the panel is owned here and never closed through AppKit.
        unsafe { panel.setReleasedWhenClosed(false) };
        panel.setLevel(NSStatusWindowLevel);
        // Presentation and geometry gate ordering on each Space. Transient
        // lets Mission Control hide the panel with the menu bar.
        panel.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::Transient
                | NSWindowCollectionBehavior::IgnoresCycle,
        );
        panel.setBackgroundColor(Some(&NSColor::clearColor()));
        panel.setOpaque(false);
        panel.setHasShadow(false);
        panel.setHidesOnDeactivate(false);
        panel.setBecomesKeyOnlyIfNeeded(true);
        let stack = NSStackView::new(mtm);
        stack.setOrientation(NSUserInterfaceLayoutOrientation::Horizontal);
        stack.setAlignment(NSLayoutAttribute::CenterY);
        stack.setSpacing(CENTER_RULE_GAP - CENTER_ROOM);
        panel.setContentView(Some(&stack));
        eprintln!(
            "centered providers: accessibility {}",
            if menu_space::trusted() {
                "granted"
            } else {
                "not granted"
            }
        );
        let (requests, jobs) = mpsc::channel::<Measurement>();
        let (results, replies) = mpsc::channel();
        std::thread::spawn(move || {
            let mut status_items = menu_space::StatusItems::default();
            let mut last_partial = None;
            while let Ok(job) = jobs.recv() {
                let edges = objc2::rc::autoreleasepool(|_| {
                    // Sample the foreground menus last: scanning status items from
                    // many processes can take longer than reading this single app.
                    let right = menu_space::trusted().then(|| {
                        status_items.start(
                            job.display_epoch,
                            job.owner,
                            job.width,
                            job.height,
                            job.chart,
                        )
                    });
                    let end = menu_space::app_menu_end(job.owner, job.width);
                    let left = menu_space::stable_menu_end(end, job.generation, &mut last_partial);
                    let reading = match (left, right) {
                        (Some(left), Some(Ok(right))) => EdgeReading::Measured(left, right),
                        (Some(left), Some(Err(unread))) => {
                            EdgeReading::ExtrasUnread(left, unread.known_start)
                        }
                        _ => EdgeReading::Unavailable,
                    };
                    Edges {
                        generation: job.generation,
                        chart: job.chart,
                        reading,
                    }
                });
                if results.send(edges).is_err() {
                    break;
                }
            }
        });
        let placement = Rc::new(Placement {
            panel,
            stack,
            chart: RefCell::default(),
            held: Cell::new(false),
            generation: Cell::new(0),
            display_epoch: Cell::new(0),
            menu_owner: Cell::new(None),
            room: Cell::new(None),
            extras_retry_until: Cell::new(None),
            requests,
            replies,
            pending: Cell::new(false),
            last_request: Cell::new(None),
            available: Cell::new(false),
            quick_retries: Cell::new(0),
        });
        let block = {
            let placement = placement.clone();
            RcBlock::new(move |notification: NonNull<NSNotification>| {
                // SAFETY: AppKit passes a live notification on the main queue.
                let notification = unsafe { notification.as_ref() };
                let name = notification.name();
                // SAFETY: these are immutable AppKit notification names.
                let (activation, termination, space) = unsafe {
                    (
                        NSWorkspaceDidActivateApplicationNotification,
                        NSWorkspaceDidTerminateApplicationNotification,
                        NSWorkspaceActiveSpaceDidChangeNotification,
                    )
                };
                if name.isEqualToString(activation) {
                    placement.tick(mtm, false);
                    return;
                }
                if quits_another_app(notification) {
                    return;
                }
                let owner_quit = name.isEqualToString(termination);
                if owner_quit || name.isEqualToString(space) {
                    placement.held.set(false);
                }
                if !owner_quit {
                    placement
                        .display_epoch
                        .set(placement.display_epoch.get().wrapping_add(1));
                }
                placement.invalidate();
                placement.tick(mtm, true);
            })
        };
        let on_tick = {
            let placement = placement.clone();
            RcBlock::new(move |_: NonNull<NSTimer>| placement.tick(mtm, false))
        };
        // SAFETY: this timer and its captured AppKit objects stay on the main run loop.
        let timer = unsafe {
            let timer = NSTimer::timerWithTimeInterval_repeats_block(TICK, true, &on_tick);
            timer.setTolerance(TICK / 4.0);
            NSRunLoop::mainRunLoop().addTimer_forMode(&timer, NSDefaultRunLoopMode);
            timer
        };
        let workspace = NSWorkspace::sharedWorkspace().notificationCenter();
        let queue = NSOperationQueue::mainQueue();
        // SAFETY: the queue confines every callback to the main thread, where
        // the block's AppKit objects and Rc state are owned.
        let observers = unsafe {
            vec![
                NSNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(
                    Some(NSApplicationDidChangeScreenParametersNotification),
                    None,
                    Some(&queue),
                    &block,
                ),
                workspace.addObserverForName_object_queue_usingBlock(
                    Some(NSWorkspaceDidActivateApplicationNotification),
                    None,
                    Some(&queue),
                    &block,
                ),
                // The app that owns the menu bar can quit while this one is in
                // front, and then no other app comes to the front.
                workspace.addObserverForName_object_queue_usingBlock(
                    Some(NSWorkspaceDidTerminateApplicationNotification),
                    None,
                    Some(&queue),
                    &block,
                ),
                workspace.addObserverForName_object_queue_usingBlock(
                    Some(NSWorkspaceActiveSpaceDidChangeNotification),
                    None,
                    Some(&queue),
                    &block,
                ),
                workspace.addObserverForName_object_queue_usingBlock(
                    Some(NSWorkspaceScreensDidWakeNotification),
                    None,
                    Some(&queue),
                    &block,
                ),
                workspace.addObserverForName_object_queue_usingBlock(
                    Some(NSWorkspaceDidWakeNotification),
                    None,
                    Some(&queue),
                    &block,
                ),
            ]
        };
        Self {
            placement,
            timer,
            observers,
        }
    }

    pub(super) fn stack(&self) -> &NSStackView {
        &self.placement.stack
    }

    pub(super) fn sync(&self, chart: Option<Retained<NSStatusItem>>, mtm: MainThreadMarker) {
        *self.placement.chart.borrow_mut() = chart;
        self.placement.tick(mtm, true);
    }

    pub(super) fn hold(&self, held: bool) {
        if self
            .placement
            .held
            .replace(held && self.placement.panel.isVisible())
            && !held
        {
            self.placement.tick(self.placement.panel.mtm(), true);
        }
    }
}

impl Drop for CenterBar {
    fn drop(&mut self) {
        self.timer.invalidate();
        let workspace = NSWorkspace::sharedWorkspace().notificationCenter();
        for observer in &self.observers {
            // SAFETY: each observer came from one of these two centers, and
            // removing it from the other is a no-op.
            unsafe {
                NSNotificationCenter::defaultCenter().removeObserver(observer.as_ref());
                workspace.removeObserver(observer.as_ref());
            }
        }
        self.placement.panel.orderOut(None);
    }
}

impl Placement {
    fn invalidate(&self) {
        self.generation.set(self.generation.get().wrapping_add(1));
        self.room.set(None);
        self.extras_retry_until.set(None);
        self.last_request.set(None);
        self.quick_retries.set(2);
    }

    fn hide(&self) {
        if self.panel.isVisible() {
            self.panel.orderOut(None);
        }
    }

    fn accept_sample(&self, sample: Edges, now: Instant) {
        self.pending.set(false);
        if sample.generation != self.generation.get() {
            return;
        }
        let chart = sample.chart;
        match sample.reading {
            EdgeReading::Measured(left, extras) => {
                self.room.set(Some(Room {
                    left,
                    extras,
                    chart,
                }));
                self.extras_retry_until.set(None);
                self.quick_retries.set(0);
                return;
            }
            EdgeReading::ExtrasUnread(left, known_start)
                if self.extras_retry_until.get().is_none() && self.panel.isVisible() =>
            {
                if let Some(room) = self.room.get() {
                    // Keep only the visible, still-fitting frame during one prompt retry.
                    // A slow host cannot move the strip into unmeasured space.
                    self.room.set(Some(Room {
                        left: left.max(room.left),
                        extras: room
                            .right(chart)
                            .into_iter()
                            .chain(known_start)
                            .reduce(f64::min),
                        chart,
                    }));
                    self.extras_retry_until.set(Some(now + SAMPLE_INTERVAL));
                    self.last_request.set(None);
                    return;
                }
            }
            _ => {}
        }
        self.room.set(None);
        self.extras_retry_until.set(None);
        self.held.set(false);
        if self.quick_retries.get() > 0 {
            self.quick_retries.set(self.quick_retries.get() - 1);
            self.last_request.set(None);
        }
    }

    /// The left edge of this app's own icon, while it shows in the menu bar.
    fn chart_start(&self, screen: &NSScreen, mtm: MainThreadMarker) -> Option<f64> {
        let frame = screen.frame();
        self.chart
            .borrow()
            .as_ref()
            .and_then(|item| item.button(mtm))
            .and_then(|button| button.window())
            .map(|window| window.frame())
            .filter(|bounds| {
                (bounds.max().y - frame.max().y).abs() <= 1.0
                    && bounds.size.width > 0.0
                    && (frame.origin.x..frame.max().x).contains(&bounds.origin.x)
            })
            .map(|bounds| bounds.origin.x)
    }

    fn tick(&self, mtm: MainThreadMarker, force_layout: bool) {
        let available = menu_space::bar_available(mtm);
        // The workspace's activation event can precede its menu owner update.
        // Check ownership on each tick before using a reply or cached edges.
        let owner = menu_space::menu_owner();
        let owner_changed = self.menu_owner.replace(owner) != owner;
        let presentation_changed = self.available.replace(available) != available;
        let layout_changed = presentation_changed || owner_changed;
        if layout_changed {
            self.held.set(false);
            self.invalidate();
        }
        let now = Instant::now();
        let sample = self.replies.try_recv().ok();
        let received = sample.is_some();
        if let Some(sample) = sample {
            self.accept_sample(sample, now);
        }
        let retry_expired = self
            .extras_retry_until
            .get()
            .is_some_and(|until| now >= until);
        if retry_expired {
            self.room.set(None);
            self.extras_retry_until.set(None);
            self.held.set(false);
        }
        let screen = NSScreen::screens(mtm).firstObject();
        let chart = screen
            .as_ref()
            .and_then(|screen| self.chart_start(screen, mtm));
        // The icon moves at any time, also while the worker reads the bar.
        let shifted = self.room.get().is_some_and(|room| room.chart != chart);
        let due = !self.pending.get()
            && (shifted
                || self
                    .last_request
                    .get()
                    .is_none_or(|last| last.elapsed() >= SAMPLE_INTERVAL));
        let changed = force_layout || layout_changed || received || retry_expired || shifted;
        if !changed && (!available || !due) {
            return;
        }
        let Some(owner) = owner.filter(|_| available) else {
            self.hide();
            return;
        };
        let Some(screen) = screen else {
            self.hide();
            return;
        };
        let frame = screen.frame();
        let top = frame.max().y;
        let bar =
            (top - screen.visibleFrame().max().y).max(NSStatusBar::systemStatusBar().thickness());
        if due {
            self.pending.set(
                self.requests
                    .send(Measurement {
                        generation: self.generation.get(),
                        display_epoch: self.display_epoch.get(),
                        owner,
                        width: frame.size.width,
                        height: bar,
                        chart,
                    })
                    .is_ok(),
            );
            self.last_request.set(Some(Instant::now()));
        }
        if !changed {
            return;
        }
        let Some(room) = self.room.get() else {
            self.hide();
            return;
        };
        let left = room.left;
        let Some(right) = room.right(chart) else {
            self.held.set(false);
            self.hide();
            return;
        };
        if !(frame.origin.x..frame.max().x).contains(&left) {
            self.held.set(false);
            self.hide();
            return;
        }
        let right = right.min(frame.max().x);
        let housing = menu_space::camera_housing(&screen);
        let old = self.panel.frame();
        // Without a full reading of the bar as it is now, the strip can stay
        // where it still fits, but neither show up nor move.
        let unconfirmed = shifted || self.extras_retry_until.get().is_some();
        let anchored = (self.held.get() || unconfirmed)
            && old.size.width > 0.0
            && old.origin.x >= left
            && old.max().x <= right
            && housing.is_none_or(|(start, end)| old.max().x <= start || old.origin.x >= end)
            && (old.max().y - top).abs() <= 1.0
            && old.size.height == bar;
        if unconfirmed {
            if !anchored {
                self.hide();
            }
            return;
        }
        let (span_left, span_right) = menu_space::free_span(left, right, housing);
        let width = self.stack.fittingSize().width.ceil();
        let Some(x) = menu_space::centered_x(width, span_left, span_right) else {
            self.held.set(false);
            self.hide();
            return;
        };
        let target = NSRect::new(NSPoint::new(x, top - bar), NSSize::new(width, bar));
        if !anchored {
            self.held.set(false);
            if old != target {
                self.panel.setFrame_display(target, true);
            }
        }
        if !self.panel.isVisible() {
            self.panel.orderFrontRegardless();
        }
    }
}

/// The app `notification` reports on.
fn app_of(notification: &NSNotification) -> Option<Retained<NSRunningApplication>> {
    // SAFETY: an immutable AppKit constant.
    let key: &AnyObject = unsafe { NSWorkspaceApplicationKey }.as_ref();
    notification
        .userInfo()
        .and_then(|info| info.objectForKey(key))
        .and_then(|app| app.downcast::<NSRunningApplication>().ok())
}

/// Whether `notification` reports an app quitting that does not own the menu
/// bar: its menus were not the ones shown. The one that does is still named
/// its owner when it quits, until another app comes to the front.
fn quits_another_app(notification: &NSNotification) -> bool {
    // SAFETY: an immutable AppKit constant.
    let quit = unsafe { NSWorkspaceDidTerminateApplicationNotification };
    if !notification.name().isEqualToString(quit) {
        return false;
    }
    match (app_of(notification), menu_space::menu_owner()) {
        (Some(app), Some(owner)) => app.processIdentifier() != owner,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_limit_follows_the_icon_left_but_never_right() {
        let room = |extras, chart| super::Room {
            left: 674.0,
            extras,
            chart,
        };
        // Another app's item, or the icon itself, limits the strip.
        let others = room(Some(920.0), Some(1120.0));
        let own = room(Some(1014.0), Some(980.0));
        assert_eq!(others.right(Some(1120.0)), Some(920.0));
        assert_eq!(own.right(Some(980.0)), Some(980.0));
        // The icon came 110 pt left, and so may have everything before it.
        assert_eq!(others.right(Some(1010.0)), Some(810.0));
        assert_eq!(own.right(Some(870.0)), Some(870.0));
        // It went right: what it was next to can still be there.
        assert_eq!(others.right(Some(1200.0)), Some(920.0));
        assert_eq!(own.right(Some(1200.0)), Some(980.0));
        // An icon that comes or goes limits the strip where it is or was.
        assert_eq!(room(Some(920.0), None).right(Some(870.0)), Some(870.0));
        assert_eq!(others.right(None), Some(920.0));
        assert_eq!(own.right(None), Some(980.0));
        assert_eq!(room(None, None).right(None), None);
    }
}
