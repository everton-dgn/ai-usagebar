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

/// Each edge with the room on its side of the strip.
enum EdgeReading {
    Measured(f64, Option<f64>),
    ExtrasUnread(f64, Option<f64>),
    Unavailable,
}

/// A strip that stays while some app does not say where its items are.
#[derive(Clone, Copy)]
struct Wait {
    /// Where the known items start, this app's own icon included.
    start: Option<f64>,
    /// Until when the first missing answer alone keeps the strip.
    retry: Option<Instant>,
    /// When the last look at the bar began, if it was free right before `start`,
    /// where the items of that app would be.
    free: Option<Instant>,
}

impl Wait {
    /// Whether only a free bar keeps the strip by now.
    fn is_extended(&self, now: Instant) -> bool {
        self.retry.is_none_or(|until| now >= until)
    }

    fn is_over(&self, now: Instant) -> bool {
        let free = self.free.map(|seen| seen + SAMPLE_INTERVAL);
        self.retry.max(free).is_none_or(|until| now >= until)
    }
}

struct Probe {
    generation: u64,
    owner: i32,
    start: f64,
    height: f64,
}

struct Gap {
    generation: u64,
    start: f64,
    /// When the look began, if it found the bar free.
    free: Option<Instant>,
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
    wait: Cell<Option<Wait>>,
    /// Whether a reading ended an extended wait before its last probe came back.
    outlasted: Cell<bool>,
    requests: Sender<Measurement>,
    replies: Receiver<Edges>,
    probes: Sender<Probe>,
    gaps: Receiver<Gap>,
    probing: Cell<bool>,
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
                            EdgeReading::ExtrasUnread(left, known_start)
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
        let (probes, wanted) = mpsc::channel::<Probe>();
        let (seen_gaps, gaps) = mpsc::channel();
        // WHY: a thread of its own. An app that hangs also holds up a probe over
        // its item, and the reading that takes the strip away must not wait.
        std::thread::spawn(move || {
            while let Ok(probe) = wanted.recv() {
                let began = Instant::now();
                let clear = objc2::rc::autoreleasepool(|_| {
                    menu_space::clear_menu_gap(probe.owner, probe.start, probe.height)
                });
                let gap = Gap {
                    generation: probe.generation,
                    start: probe.start,
                    free: clear.then_some(began),
                };
                if seen_gaps.send(gap).is_err() {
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
            wait: Cell::new(None),
            outlasted: Cell::new(false),
            requests,
            replies,
            probes,
            gaps,
            probing: Cell::new(false),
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
        self.wait.set(None);
        self.last_request.set(None);
        self.quick_retries.set(2);
    }

    fn hide(&self) {
        if self.panel.isVisible() {
            self.panel.orderOut(None);
        }
    }

    /// The strip can be all that a probe of the gap found, so it is read again
    /// once nothing can find it there anymore.
    fn leave(&self, now: Instant) {
        self.hide();
        self.held.set(false);
        self.bar_changed.set(Some(now));
        self.last_request.set(None);
    }

    fn accept_gap(&self, gap: Gap, now: Instant) {
        self.probing.set(false);
        let outlasted = self.outlasted.take();
        if gap.generation != self.generation.get() {
            return;
        }
        let wait = self.wait.get();
        let wait = wait.filter(|wait| wait.start == Some(gap.start));
        let extended = wait.is_some_and(|wait| wait.is_extended(now));
        // What it found can be an item that a reading since then knows.
        let known = self.edges.get().and_then(|(_, right)| right);
        let news = wait.is_some() || known.is_none_or(|x| x >= gap.start);
        if gap.free.is_none() && (extended || outlasted) && news {
            // A reading under way can be older than what the probe found.
            self.generation.set(self.generation.get().wrapping_add(1));
            self.edges.set(None);
            self.wait.set(None);
            self.leave(now);
        } else if let Some(wait) = wait {
            let free = gap.free;
            self.wait.set(Some(Wait { free, ..wait }));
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
                let wait = self.wait.take();
                let extended = wait.is_some_and(|wait| wait.is_extended(now));
                self.outlasted.set(extended && self.probing.get());
                self.quick_retries.set(0);
                return;
            }
            EdgeReading::ExtrasUnread(left, known_start) if self.panel.isVisible() => {
                // Keep only the visible, still-fitting frame, during one prompt retry
                // or for as long as the bar is seen to be free next to it.
                let start = known_start.map(|x| self.icon.get().map_or(x, |own| own.min(x)));
                let earlier = self.wait.get();
                let wait = Wait {
                    start,
                    retry: earlier.is_none().then_some(now + SAMPLE_INTERVAL),
                    free: earlier
                        .filter(|wait| wait.start == start)
                        .and_then(|wait| wait.free),
                };
                if let Some((previous_left, right)) = self.edges.get()
                    && !wait.is_over(now)
                {
                    // A slow host cannot move the strip into unmeasured space.
                    let left = left.max(previous_left);
                    let right = right.into_iter().chain(known_start).reduce(f64::min);
                    if self.fits(left, right.unwrap_or(f64::INFINITY)) {
                        self.edges.set(Some((left, right)));
                        self.wait.set(Some(wait));
                        // WHY: the bar is read when it would be had the strip left
                        // now. A reading from before that could put it over an item
                        // that the later one finds.
                        match earlier {
                            None => self.last_request.set(None),
                            Some(Wait {
                                retry: Some(until), ..
                            }) if now < until => {
                                self.bar_changed.set(Some(now));
                                self.last_request.set(None);
                            }
                            _ => {}
                        }
                        return;
                    }
                }
            }
            _ => {}
        }
        self.edges.set(None);
        self.wait.set(None);
        if self.panel.isVisible() {
            self.leave(now);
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
        if let Ok(gap) = self.gaps.try_recv() {
            self.accept_gap(gap, now);
        }
        if let Some(sample) = sample {
            self.accept_sample(sample, now);
        }
        let expired = self.wait.get().is_some_and(|wait| wait.is_over(now));
        if expired {
            self.edges.set(None);
            self.wait.set(None);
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
        let to_probe = self.wait.get().and_then(|wait| wait.start);
        let to_probe = to_probe.filter(|_| !self.probing.get());
        let changed = force_layout || layout_changed || icon_moved || received || expired;
        if !changed && to_probe.is_none() && (!available || !due) {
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
        if let Some(start) = to_probe {
            let probe = Probe {
                generation: self.generation.get(),
                owner,
                start,
                height: bar,
            };
            self.probing.set(self.probes.send(probe).is_ok());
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
        let waiting_for_extras = self.wait.get().is_some();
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
                self.edges.set(None);
                self.wait.set(None);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_strip_stays_for_one_retry_and_past_it_while_the_bar_is_seen_free() {
        let began = Instant::now();
        let at = |ms| began + Duration::from_millis(ms);
        let ends = |retry: Option<u64>, free: Option<u64>| {
            let wait = Wait {
                start: Some(1200.0),
                retry: retry.map(at),
                free: free.map(at),
            };
            (0..3000).find(|&ms| wait.is_over(at(ms)))
        };
        assert_eq!(ends(Some(750), None), Some(750));
        assert_eq!(ends(Some(750), Some(100)), Some(850));
        // The second missing answer ends the retry, and a taken bar the rest.
        assert_eq!(ends(None, Some(100)), Some(850));
        assert_eq!(ends(None, None), Some(0));
    }
}
