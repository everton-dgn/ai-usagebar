//! The centered providers' panel: a borderless window over the free stretch
//! of the menu bar, measured again as apps come to the front.

use block2::RcBlock;
use objc2::MainThreadOnly;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2_app_kit::{
    NSApplicationDidChangeScreenParametersNotification, NSBackingStoreType, NSButton, NSColor,
    NSLayoutAttribute, NSPanel, NSRunningApplication, NSScreen, NSStackView,
    NSStackViewSpacingUseDefault, NSStatusBar, NSStatusItem, NSStatusWindowLevel,
    NSUserInterfaceLayoutOrientation, NSView, NSWindowCollectionBehavior, NSWindowStyleMask,
    NSWorkspace, NSWorkspaceActiveSpaceDidChangeNotification, NSWorkspaceApplicationKey,
    NSWorkspaceDidActivateApplicationNotification, NSWorkspaceDidTerminateApplicationNotification,
    NSWorkspaceDidWakeNotification, NSWorkspaceScreensDidWakeNotification,
};
use objc2_foundation::{
    MainThreadMarker, NSDate, NSNotification, NSNotificationCenter, NSObjectProtocol,
    NSOperationQueue, NSPoint, NSRect, NSRunLoop, NSRunLoopCommonModes, NSSize, NSTimer,
};
use std::cell::{Cell, RefCell};
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use super::menu_space::{self, UnreadStatusItems};

/// The centered row's gap between two accounts, and around a rule.
pub(super) const CENTER_ACCOUNT_GAP: f64 = 20.0;
const CENTER_RULE_GAP: f64 = 28.0;
/// Room a centered button keeps on each side of its content, where the
/// highlight of an open item shows; taken back out of the row's spacing.
pub(super) const CENTER_ROOM: f64 = 6.0;
/// Nothing announces that this app's own icon moved, and looking is cheap. AX
/// queries can time out in other processes, so one worker samples the edges.
const TICK: f64 = 0.15;
const SAMPLE_INTERVAL: Duration = Duration::from_millis(750);
/// How long to wait before reading a bar that this app saw change. The items
/// next to its icon take a few milliseconds to report where they went, and so
/// does a probe to miss a strip that left.
const SETTLE: Duration = Duration::from_millis(100);

struct Edges {
    generation: u64,
    reading: EdgeReading,
}

enum EdgeReading {
    Measured(f64, Option<f64>),
    ExtrasUnread {
        left: f64,
        known_start: Option<f64>,
        clear: bool,
    },
    Unavailable,
}

struct Measurement {
    generation: u64,
    display_epoch: u64,
    owner: i32,
    width: f64,
    height: f64,
    icon: Option<f64>,
}

struct Placement {
    panel: Retained<NSPanel>,
    stack: Retained<NSStackView>,
    chart: RefCell<Option<Retained<NSStatusItem>>>,
    held: Cell<bool>,
    /// How many providers the panel was last laid out for, first to last.
    shown: Cell<usize>,
    generation: Cell<u64>,
    display_epoch: Cell<u64>,
    bar: menu_space::BarState,
    menu_owner: Cell<Option<i32>>,
    /// The left edge of this app's own icon on the last tick. Nothing announces
    /// that it moved.
    icon: Cell<Option<f64>>,
    bar_changed: Cell<Option<Instant>>,
    edges: Cell<Option<(f64, Option<f64>)>>,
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
    _watch: menu_space::BarWatch,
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
                            job.icon,
                        )
                    });
                    let end = menu_space::app_menu_end(job.owner, job.width);
                    let left = menu_space::stable_menu_end(end, job.generation, &mut last_partial);
                    let reading = match (left, right) {
                        (Some(left), Some(Ok(right))) => EdgeReading::Measured(left, right),
                        (Some(left), Some(Err(UnreadStatusItems::Partial(known_start)))) => {
                            EdgeReading::ExtrasUnread {
                                left,
                                known_start,
                                clear: false,
                            }
                        }
                        (Some(left), Some(Err(UnreadStatusItems::Clear(known_start)))) => {
                            EdgeReading::ExtrasUnread {
                                left,
                                known_start: Some(known_start),
                                clear: true,
                            }
                        }
                        _ => EdgeReading::Unavailable,
                    };
                    Edges {
                        generation: job.generation,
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
            shown: Cell::new(0),
            generation: Cell::new(0),
            display_epoch: Cell::new(0),
            bar: menu_space::BarState::default(),
            menu_owner: Cell::new(None),
            icon: Cell::new(None),
            bar_changed: Cell::new(None),
            edges: Cell::new(None),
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
                    placement.bar.expire();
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
            // Also while one of this app's own menus is open.
            NSRunLoop::mainRunLoop().addTimer_forMode(&timer, NSRunLoopCommonModes);
            timer
        };
        // A report can come in the middle of a tick, so it is the next one that
        // acts on it, at once.
        let watch = {
            let placement = placement.clone();
            let timer = timer.clone();
            menu_space::BarWatch::new(mtm, move || {
                placement.bar.expire();
                timer.setFireDate(&NSDate::now());
            })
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
            _watch: watch,
        }
    }

    pub(super) fn stack(&self) -> &NSStackView {
        &self.placement.stack
    }

    pub(super) fn sync(&self, chart: Option<Retained<NSStatusItem>>, mtm: MainThreadMarker) {
        *self.placement.chart.borrow_mut() = chart;
        // The host may have rebuilt the providers, and then they all show.
        self.placement.show_first(self.placement.shown.get());
        self.placement.tick(mtm, true);
    }

    pub(super) fn hold(&self, held: bool) {
        let holds = self.placement.held.get() || self.placement.panel.isVisible();
        if self.placement.held.replace(held && holds) && !held {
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
        self.edges.set(None);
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
        match sample.reading {
            EdgeReading::Measured(left, right) => {
                self.edges.set(Some((left, right)));
                self.extras_retry_until.set(None);
                self.quick_retries.set(0);
                return;
            }
            EdgeReading::ExtrasUnread {
                left,
                known_start,
                clear,
            } if self.panel.isVisible() && (clear || self.extras_retry_until.get().is_none()) => {
                if let Some((previous_left, right)) = self.edges.get() {
                    // Keep only the visible, still-fitting frame, during one prompt retry
                    // or for as long as the bar is seen to be free next to it.
                    // A slow host cannot move the strip into unmeasured space.
                    let left = left.max(previous_left);
                    let right = right.into_iter().chain(known_start).reduce(f64::min);
                    if self.fits(left, right.unwrap_or(f64::INFINITY)) {
                        self.edges.set(Some((left, right)));
                        self.extras_retry_until.set(Some(now + SAMPLE_INTERVAL));
                        self.last_request.set(None);
                        return;
                    }
                }
            }
            _ => {}
        }
        self.edges.set(None);
        self.extras_retry_until.set(None);
        if self.panel.isVisible() {
            // The strip can be all that a probe of the gap found.
            self.hide();
            self.held.set(false);
            self.bar_changed.set(Some(now));
            self.last_request.set(None);
        } else if self.quick_retries.get() > 0 {
            self.quick_retries.set(self.quick_retries.get() - 1);
            self.last_request.set(None);
        }
    }

    /// Shows the first `count` providers, and the rules between them.
    fn show_first(&self, count: usize) {
        self.shown.set(count);
        let mut seen = 0;
        for view in self.stack.arrangedSubviews() {
            // A rule belongs to the provider it leads to.
            let place = seen;
            seen += usize::from(is_provider(&view));
            let hidden = place >= count;
            if view.isHidden() != hidden {
                view.setHidden(hidden);
            }
        }
    }

    /// How many providers `room` has space for, first to last.
    fn count_within(&self, room: f64) -> usize {
        let mut width = 0.0;
        let mut count = 0;
        for view in self.stack.arrangedSubviews() {
            width += view.intrinsicContentSize().width;
            if width.ceil() > room {
                break;
            }
            count += usize::from(is_provider(&view));
            let gap = self.stack.customSpacingAfterView(&view);
            width += if gap == NSStackViewSpacingUseDefault {
                self.stack.spacing()
            } else {
                gap
            };
        }
        count
    }

    /// Shows as many providers as fit between these edges, and returns where
    /// the strip starts and its width. The first ones stay: they follow the
    /// order of the popover's cards.
    fn fill(&self, left: f64, right: f64) -> Option<(f64, f64)> {
        (1..=self.count_within(right.floor() - left.ceil()))
            .rev()
            .find_map(|count| {
                self.show_first(count);
                let width = self.stack.fittingSize().width.ceil();
                menu_space::centered_x(width, left, right).map(|x| (x, width))
            })
    }

    /// Where the strip starts and ends if it stays in place. The panel grows to
    /// the right on its own as its providers take more room.
    fn reach(&self) -> (f64, f64) {
        let frame = self.panel.frame();
        let width = self.stack.fittingSize().width.ceil();
        let empty = width <= 0.0 || frame.size.width <= 0.0;
        let width = if empty {
            0.0
        } else {
            width.max(frame.size.width)
        };
        (frame.origin.x, frame.origin.x + width)
    }

    /// Whether the strip can stay where it is between these edges.
    fn fits(&self, left: f64, right: f64) -> bool {
        let (start, end) = self.reach();
        start < end && start >= left && end <= right
    }

    /// The left edge of this app's own icon, while it shows in the menu bar.
    fn icon_start(&self, screen: &NSScreen, mtm: MainThreadMarker) -> Option<f64> {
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
        if force_layout {
            self.bar.expire();
        }
        let (available, owner) = self
            .bar
            .get(|| (menu_space::bar_available(mtm), menu_space::menu_owner()));
        let owner_changed = self.menu_owner.replace(owner) != owner;
        let presentation_changed = self.available.replace(available) != available;
        let layout_changed = presentation_changed || owner_changed;
        if layout_changed {
            self.held.set(false);
            self.invalidate();
        }
        let now = Instant::now();
        let screen = NSScreen::screens(mtm).firstObject();
        let icon = screen
            .as_ref()
            .and_then(|screen| self.icon_start(screen, mtm));
        let icon_moved = self.icon.replace(icon) != icon;
        if icon_moved {
            // The items before it may have moved too, and by any distance. A new
            // epoch also has the worker forget where it last saw each of them.
            self.bar_changed.set(Some(now));
            self.display_epoch
                .set(self.display_epoch.get().wrapping_add(1));
            self.invalidate();
        }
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
            self.edges.set(None);
            self.extras_retry_until.set(None);
            self.held.set(false);
        }
        let due = !self.pending.get()
            && self
                .bar_changed
                .get()
                .is_none_or(|changed| changed.elapsed() >= SETTLE)
            && self
                .last_request
                .get()
                .is_none_or(|last| last.elapsed() >= SAMPLE_INTERVAL);
        let changed = force_layout || layout_changed || icon_moved || received || retry_expired;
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
                        icon,
                    })
                    .is_ok(),
            );
            self.last_request.set(Some(Instant::now()));
        }
        let Some((left, extras)) = self.edges.get() else {
            self.hide();
            return;
        };
        let Some(right) = icon.into_iter().chain(extras).reduce(f64::min) else {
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
        let waiting_for_extras = self.extras_retry_until.get().is_some();
        let anchored = (self.held.get() || waiting_for_extras)
            && self.fits(left, right)
            && housing.is_none_or(|(from, to)| {
                let (start, end) = self.reach();
                end <= from || start >= to
            })
            && (old.max().y - top).abs() <= 1.0
            && old.size.height == bar;
        if waiting_for_extras {
            if !anchored {
                self.hide();
            }
            return;
        }
        if !anchored {
            self.held.set(false);
            let (span_left, span_right) = menu_space::free_span(left, right, housing);
            let Some((x, width)) = self.fill(span_left, span_right) else {
                self.hide();
                return;
            };
            let target = NSRect::new(NSPoint::new(x, top - bar), NSSize::new(width, bar));
            if old != target {
                self.panel.setFrame_display(target, true);
            }
        }
        if !self.panel.isVisible() {
            self.panel.orderFrontRegardless();
        }
    }
}

/// Whether `view` is a provider of the strip, rather than a rule.
fn is_provider(view: &NSView) -> bool {
    view.downcast_ref::<NSButton>().is_some()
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
