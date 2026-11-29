//! Pre-emptive maximize interception: catch the most common maximize gestures *before*
//! Windows maximizes the window, so there is no maximize animation to flash.
//!
//! * Maximize-button click: the press on `HTMAXBUTTON` and its release are swallowed. If
//!   the release is still over the button, the main thread places the window (a press
//!   that slides off the button cancels, as normal).
//! * Title-bar double-click: low-level hooks never see `WM_LBUTTONDBLCLK` (Windows
//!   synthesizes it later, per window), so double-clicks are recognized here from two
//!   presses on the same caption within the system double-click time and rectangle. The
//!   second press and its release are swallowed, so Windows never sees a double-click.
//! * Win+Up: the Up key is swallowed while a Win key is held, and a no-op "mask" key is
//!   injected so releasing Win does not open the Start menu.
//!
//! Everything else (drag to the top edge, apps whose title bars don't answer
//! `WM_NCHITTEST`, programmatic maximizes) still goes through the WinEvent path, which
//! corrects the window after the fact.
//!
//! The hooks run on a dedicated thread that does nothing else: Windows holds every
//! mouse/keyboard event system-wide until a low-level hook returns, and silently
//! removes hooks that are slow. The only blocking call there is a `WM_NCHITTEST`
//! (on button presses only) with a 40 ms timeout, and it aborts if the target hangs.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU8, AtomicU32, Ordering};
use std::sync::{Mutex, mpsc};
use std::thread::JoinHandle;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::HiDpi::PhysicalToLogicalPointForPerMonitorDPI;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetDoubleClickTime, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, MOUSE_EVENT_FLAGS, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEINPUT,
    SendInput, VIRTUAL_KEY, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GA_ROOT, GetAncestor, GetForegroundWindow, GetMessageW, GetSystemMetrics,
    HC_ACTION, HHOOK, KBDLLHOOKSTRUCT, MSG, MSLLHOOKSTRUCT, PostMessageW, PostThreadMessageW, SM_CXDOUBLECLK,
    SM_CXDRAG, SM_CYDOUBLECLK, SM_CYDRAG, SMTO_ABORTIFHUNG, SMTO_BLOCK, SendMessageTimeoutW, SetWindowsHookExW,
    UnhookWindowsHookEx, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_APP, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEMOVE, WM_NCHITTEST, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP, WindowFromPoint,
};

use crate::config::BypassModifier;
use crate::engine::Hwnd;
use crate::geometry::{Point, Rect};
use crate::win::{hwnd_from, hwnd_key};
use crate::window;

/// Posted to the main window: `wParam` = target HWND, `lParam` = [`Kind`].
pub const WM_APP_PREEMPT: u32 = WM_APP + 2;
/// Posted to the hook thread itself: inject the Start-menu mask key.
const WM_APP_MASK: u32 = WM_APP + 3;
/// Unassigned virtual key used to "mask" a Win press (same trick AutoHotkey uses).
const VK_MASK: u16 = 0xE8;
const HT_MAXBUTTON: u32 = 9;
const HT_CAPTION: u32 = 2;
const HIT_TEST_TIMEOUT_MS: u32 = 40;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(isize)]
pub enum Kind {
    MaxButton = 1,
    CaptionDoubleClick = 2,
    WinUp = 3,
    /// Win + bypass modifier (Shift by default) + Up: normal full-monitor maximize.
    WinUpFull = 4,
    /// Maximize button / title-bar double-click with the bypass modifier held: not
    /// swallowed (Windows maximizes natively), but the main thread is told right away so
    /// the result isn't redirected even if the modifier is released before Windows acts.
    Bypassed = 5,
    /// The title bar of a locked (zone-maximized) window is being dragged: restore its
    /// pre-snap size under the cursor and let the move continue (drag to restore).
    DragRestore = 6,
    /// A maximize gesture may follow (the maximize button is pressed, or a title-bar
    /// click may become a double-click): get the window's picture ready for the
    /// animation now, so it can start as soon as the gesture completes.
    Prepare = 7,
}

impl Kind {
    pub fn from_raw(v: isize) -> Option<Self> {
        Some(match v {
            1 => Kind::MaxButton,
            2 => Kind::CaptionDoubleClick,
            3 => Kind::WinUp,
            4 => Kind::WinUpFull,
            5 => Kind::Bypassed,
            6 => Kind::DragRestore,
            7 => Kind::Prepare,
            _ => return None,
        })
    }

    pub fn label(self) -> &'static str {
        match self {
            Kind::MaxButton => "maximize button",
            Kind::CaptionDoubleClick => "title-bar double-click",
            Kind::WinUp => "Win+Up",
            Kind::WinUpFull => "Win+bypass+Up",
            Kind::Bypassed => "bypass-modifier click",
            Kind::DragRestore => "title-bar drag (restore)",
            Kind::Prepare => "maximize gesture starting",
        }
    }
}

// ---------------------------------------------------------------------------------------
// Pure gesture recognition
// ---------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DoubleClick {
    pub time_ms: u32,
    pub cx: i32,
    pub cy: i32,
}

/// A left-button press, already hit-tested by the caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Press {
    pub root: Hwnd,
    pub hit: u32,
    pub pt: Point,
    pub time: u32,
    /// Interception allowed for this press: window is a normal (not maximized) candidate,
    /// interception is enabled, not paused.
    pub eligible: bool,
    /// The bypass modifier is held: recognize the gesture but let Windows do it natively.
    pub bypass: bool,
    /// The window is zone-maximized and locked: its edges don't resize, and dragging its
    /// title bar restores its pre-snap size (like a truly maximized window).
    pub locked: bool,
}

/// Whether the cursor at `pt` is still within the drag rectangle around the press at
/// `start`, so a held title-bar press is still a click. The rectangle is the one Windows
/// uses (`DragDetect`, and dragging a truly maximized window's title bar): `drag` pixels
/// on each side of the press, the right and bottom edges excluded. With Windows' default
/// of 4, a drag starts 4 pixels right or down, or 5 left or up, at any display scaling.
fn in_drag_rect(start: Point, pt: Point, (cx, cy): (i32, i32)) -> bool {
    (start.x - cx..start.x + cx).contains(&pt.x) && (start.y - cy..start.y + cy).contains(&pt.y)
}

/// `WM_NCHITTEST` results for the resize borders and the size grip.
pub fn is_resize_hit(hit: u32) -> bool {
    // HTSIZE (4), HTLEFT..HTBOTTOMRIGHT (10..=17).
    hit == 4 || (10..=17).contains(&hit)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Pass,
    Swallow,
    /// Swallow and ask the main thread to place this window.
    Fire(Hwnd, Kind),
    /// Let the event through, but tell the main thread (bypass gesture).
    Notice(Hwnd),
    /// Swallow this Win-key release and replay it after a mask key, so the shell sees
    /// "Win + some key" instead of a lone Win press (which opens the Start menu).
    ReplayWinRelease(u16),
    /// Let the event through and ask the main thread to drag-restore this locked window.
    DragRestore(Hwnd),
    /// Swallow this release and replay the whole click (press + release): a press on a
    /// locked window's title bar was held back to see whether it becomes a drag; it didn't.
    ReplayClick,
}

impl Verdict {
    pub fn swallows(self) -> bool {
        !matches!(self, Verdict::Pass | Verdict::Notice(_) | Verdict::DragRestore(_))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pending {
    MaxButton(Hwnd),
    CaptionDouble(Hwnd),
    /// A press on a locked window's resize border: swallowed, and so is its release.
    BlockedResize,
    /// A press on a locked window's title bar, held back: a drag restores the window, a
    /// release without moving replays the click.
    CaptionHold {
        root: Hwnd,
        start: Point,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LastCaptionClick {
    root: Hwnd,
    pt: Point,
    time: u32,
}

#[derive(Debug, Default)]
pub struct Recognizer {
    pending: Option<Pending>,
    last_caption: Option<LastCaptionClick>,
    lwin: bool,
    rwin: bool,
    swallowing_up_key: bool,
    /// We swallowed Up during this Win press: the Win release must be masked.
    replay_win_release: bool,
}

impl Recognizer {
    /// Left button pressed.
    pub fn press(&mut self, p: Press, dbl: DoubleClick) -> Verdict {
        // A new press always resolves any half-finished gesture.
        self.pending = None;
        if !p.eligible && !p.locked {
            self.last_caption = None;
            return Verdict::Pass;
        }
        // Locked window (the bypass modifier unlocks it for this press).
        if p.locked && !p.bypass && is_resize_hit(p.hit) {
            self.last_caption = None;
            self.pending = Some(Pending::BlockedResize);
            return Verdict::Swallow;
        }
        match p.hit {
            HT_MAXBUTTON if p.eligible => {
                self.last_caption = None;
                if p.bypass {
                    return Verdict::Notice(p.root);
                }
                self.pending = Some(Pending::MaxButton(p.root));
                Verdict::Swallow
            }
            HT_CAPTION => {
                let is_double = p.eligible
                    && self.last_caption.is_some_and(|prev| {
                        prev.root == p.root
                            && p.time.wrapping_sub(prev.time) <= dbl.time_ms
                            && (p.pt.x - prev.pt.x).abs() <= dbl.cx / 2
                            && (p.pt.y - prev.pt.y).abs() <= dbl.cy / 2
                    });
                if is_double {
                    self.last_caption = None;
                    if p.bypass {
                        return Verdict::Notice(p.root);
                    }
                    self.pending = Some(Pending::CaptionDouble(p.root));
                    Verdict::Swallow
                } else {
                    self.last_caption = Some(LastCaptionClick {
                        root: p.root,
                        pt: p.pt,
                        time: p.time,
                    });
                    if p.locked && !p.bypass {
                        // Hold the press back: is it a click or the start of a drag?
                        self.pending = Some(Pending::CaptionHold {
                            root: p.root,
                            start: p.pt,
                        });
                        Verdict::Swallow
                    } else {
                        Verdict::Pass
                    }
                }
            }
            _ => {
                self.last_caption = None;
                Verdict::Pass
            }
        }
    }

    /// The window and hit-test result needed to finish a maximize-button gesture.
    #[cfg(test)]
    pub fn release_needs_hit_test(&self) -> bool {
        matches!(self.pending, Some(Pending::MaxButton(_)))
    }

    /// Left button released. `still_on_button` is the hit-test at release (only asked
    /// for when [`release_needs_hit_test`](Self::release_needs_hit_test) is true).
    pub fn release(&mut self, still_on_button: impl FnOnce(Hwnd) -> bool) -> Verdict {
        match self.pending.take() {
            Some(Pending::MaxButton(root)) => {
                if still_on_button(root) {
                    Verdict::Fire(root, Kind::MaxButton)
                } else {
                    Verdict::Swallow // slid off the button: cancelled, like a normal button
                }
            }
            Some(Pending::CaptionDouble(root)) => Verdict::Fire(root, Kind::CaptionDoubleClick),
            Some(Pending::BlockedResize) => Verdict::Swallow,
            // Released without dragging: it was a plain click after all.
            Some(Pending::CaptionHold { .. }) => Verdict::ReplayClick,
            None => Verdict::Pass,
        }
    }

    /// The mouse moved (with the left button down, if a press is pending). `drag` is the
    /// drag distance (Windows' own or the user's, see [`configure`]); see [`in_drag_rect`].
    pub fn moved(&mut self, pt: Point, drag: (i32, i32)) -> Verdict {
        if let Some(Pending::CaptionHold { root, start }) = self.pending
            && !in_drag_rect(start, pt, drag)
        {
            self.pending = None;
            self.last_caption = None;
            return Verdict::DragRestore(root);
        }
        Verdict::Pass
    }

    /// Whether mouse moves matter right now (so the hook can skip them cheaply).
    pub fn wants_moves(&self) -> bool {
        matches!(self.pending, Some(Pending::CaptionHold { .. }))
    }

    /// The window whose maximize button is being pressed (its release will maximize it).
    pub fn pressing_max_button(&self) -> Option<Hwnd> {
        match self.pending {
            Some(Pending::MaxButton(root)) => Some(root),
            _ => None,
        }
    }

    /// After a release: if it ended a plain click on a title bar (released where it was
    /// pressed, within the double-click time), the window a second click would maximize.
    /// A release that ended a double-click, or a drag, returns `None`.
    pub fn first_caption_click(&self, pt: Point, time: u32, dbl: DoubleClick) -> Option<Hwnd> {
        let prev = self.last_caption?;
        (time.wrapping_sub(prev.time) <= dbl.time_ms
            && (pt.x - prev.pt.x).abs() <= dbl.cx / 2
            && (pt.y - prev.pt.y).abs() <= dbl.cy / 2)
            .then_some(prev.root)
    }

    /// Whether this key event is a Windows key going down while neither was held (not
    /// auto-repeat): Win+Up may follow. Ask before [`key`](Self::key) records it.
    pub fn win_goes_down(&self, vk: u16, down: bool) -> bool {
        down && matches!(VIRTUAL_KEY(vk), VK_LWIN | VK_RWIN) && !(self.lwin || self.rwin)
    }

    /// A key event. `intercept` returns the foreground window to place when Win+Up may
    /// be intercepted now (enabled, eligible window, no Shift/Ctrl/Alt), else `None`.
    pub fn key(&mut self, vk: u16, down: bool, intercept: impl FnOnce() -> Option<(Hwnd, Kind)>) -> Verdict {
        match VIRTUAL_KEY(vk) {
            VK_LWIN | VK_RWIN => {
                if VIRTUAL_KEY(vk) == VK_LWIN {
                    self.lwin = down;
                } else {
                    self.rwin = down;
                }
                if !down && self.replay_win_release {
                    // The replayed (injected) release comes back through the hook with
                    // the flag cleared, so it passes.
                    self.replay_win_release = false;
                    return Verdict::ReplayWinRelease(vk);
                }
                Verdict::Pass
            }
            VK_UP => {
                if !down {
                    if self.swallowing_up_key {
                        self.swallowing_up_key = false;
                        return Verdict::Swallow;
                    }
                    return Verdict::Pass;
                }
                if self.swallowing_up_key {
                    return Verdict::Swallow; // auto-repeat while held
                }
                if !(self.lwin || self.rwin) {
                    return Verdict::Pass;
                }
                match intercept() {
                    Some((h, kind)) => {
                        self.swallowing_up_key = true;
                        self.replay_win_release = true;
                        Verdict::Fire(h, kind)
                    }
                    None => Verdict::Pass,
                }
            }
            _ => Verdict::Pass,
        }
    }
}

/// What Win+Up should do with the given modifiers held. `None` leaves the keystroke to
/// Windows (e.g. Win+Shift+Up "stretch vertically" when the bypass is disabled, or any
/// other combination).
pub fn win_up_action(shift: bool, ctrl: bool, alt: bool, bypass: BypassModifier, bypass_enabled: bool) -> Option<Kind> {
    let bypass_held = match bypass {
        BypassModifier::Shift => shift,
        BypassModifier::Ctrl => ctrl,
        BypassModifier::Alt => alt,
        BypassModifier::None => false,
    };
    let other_held = (shift && bypass != BypassModifier::Shift)
        || (ctrl && bypass != BypassModifier::Ctrl)
        || (alt && bypass != BypassModifier::Alt);
    if other_held {
        return None;
    }
    if bypass_held {
        return bypass_enabled.then_some(Kind::WinUpFull);
    }
    Some(Kind::WinUp)
}

// ---------------------------------------------------------------------------------------
// Shared switches (written by the main thread, read by the hook thread)
// ---------------------------------------------------------------------------------------

static TARGET: AtomicIsize = AtomicIsize::new(0);
static MOUSE_ON: AtomicBool = AtomicBool::new(false);
static WIN_UP_ON: AtomicBool = AtomicBool::new(false);
static WIN_UP_BYPASS_ON: AtomicBool = AtomicBool::new(false);
static PAUSED: AtomicBool = AtomicBool::new(false);
static BYPASS: AtomicU8 = AtomicU8::new(0);
static LOCK_ON: AtomicBool = AtomicBool::new(false);
/// The drag distance that restores a locked window, in pixels; 0 = Windows' own.
static DRAG_DISTANCE: AtomicU32 = AtomicU32::new(0);
/// Zone-maximized windows and the window rect we put each in. A window is locked only
/// while it's still exactly there (moved or resized by anything else = unlocked).
static LOCKED: Mutex<Vec<(Hwnd, Rect)>> = Mutex::new(Vec::new());
/// `dwExtraInfo` of mouse input we inject ourselves, so the hook lets it through.
const INJECTED: usize = 0x465A_4D31; // "FZM1"
/// Posted to the hook thread itself: replay a held-back title-bar click.
const WM_APP_CLICK: u32 = WM_APP + 5;

/// The physical left button, as last seen by the hook. (A swallowed press never reaches
/// Windows' own key state, so `GetAsyncKeyState` can't tell.)
static LEFT_HELD: AtomicBool = AtomicBool::new(false);

/// Whether the user is physically holding the left button.
pub fn left_button_held() -> bool {
    LEFT_HELD.load(Ordering::Relaxed)
}

/// Lock (or with `None`, unlock) a window the main thread zone-maximized.
pub fn set_locked(hwnd: Hwnd, at: Option<Rect>) {
    let Ok(mut locked) = LOCKED.lock() else { return };
    locked.retain(|(h, _)| *h != hwnd);
    if let Some(r) = at {
        locked.push((hwnd, r));
    }
}

/// Whether `root` is a locked window right now (it's still where we put it).
fn is_locked(root: HWND) -> bool {
    if !LOCK_ON.load(Ordering::Relaxed) {
        return false;
    }
    let Ok(mut locked) = LOCKED.lock() else { return false };
    let key = hwnd_key(root);
    let Some(i) = locked.iter().position(|(h, _)| *h == key) else {
        return false;
    };
    if window::window_rect(root).is_some_and(|now| now.approx_eq(&locked[i].1, 2)) {
        true
    } else {
        // Moved or resized since (FancyZones, the app, the keyboard): no longer locked.
        locked.swap_remove(i);
        false
    }
}

/// `drag_distance`: how far the cursor moves, holding a locked window's title bar, before
/// the window restores; `None` = Windows' own drag distance.
pub fn configure(
    mouse: bool,
    win_up: bool,
    win_up_bypass: bool,
    bypass: BypassModifier,
    lock: bool,
    drag_distance: Option<u32>,
) {
    LOCK_ON.store(lock, Ordering::Relaxed);
    DRAG_DISTANCE.store(drag_distance.unwrap_or(0), Ordering::Relaxed);
    MOUSE_ON.store(mouse, Ordering::Relaxed);
    WIN_UP_ON.store(win_up, Ordering::Relaxed);
    WIN_UP_BYPASS_ON.store(win_up_bypass, Ordering::Relaxed);
    BYPASS.store(
        match bypass {
            BypassModifier::None => 0,
            BypassModifier::Shift => 1,
            BypassModifier::Ctrl => 2,
            BypassModifier::Alt => 3,
        },
        Ordering::Relaxed,
    );
}

/// Windows' drag distance (`SM_CXDRAG`, `SM_CYDRAG`): 4 pixels each way unless changed
/// in Windows. Not scaled with the display.
pub fn windows_drag_distance() -> (i32, i32) {
    unsafe { (GetSystemMetrics(SM_CXDRAG), GetSystemMetrics(SM_CYDRAG)) }
}

/// The drag distance that restores a locked window: the user's, or Windows' own.
fn drag_distance() -> (i32, i32) {
    match i32::try_from(DRAG_DISTANCE.load(Ordering::Relaxed)) {
        Ok(d) if d > 0 => (d, d),
        _ => windows_drag_distance(),
    }
}

pub fn set_paused(paused: bool) {
    PAUSED.store(paused, Ordering::Relaxed);
}

fn key_held(vk: VIRTUAL_KEY) -> bool {
    (unsafe { GetAsyncKeyState(i32::from(vk.0)) } as u16 & 0x8000) != 0
}

fn bypass_modifier() -> BypassModifier {
    match BYPASS.load(Ordering::Relaxed) {
        1 => BypassModifier::Shift,
        2 => BypassModifier::Ctrl,
        3 => BypassModifier::Alt,
        _ => BypassModifier::None,
    }
}

fn bypass_held() -> bool {
    match bypass_modifier() {
        BypassModifier::Shift => key_held(VK_SHIFT),
        BypassModifier::Ctrl => key_held(VK_CONTROL),
        BypassModifier::Alt => key_held(VK_MENU),
        BypassModifier::None => false,
    }
}

// ---------------------------------------------------------------------------------------
// Hook thread
// ---------------------------------------------------------------------------------------

thread_local! {
    static RECOGNIZER: RefCell<Recognizer> = RefCell::new(Recognizer::default());
}

fn root_at(pt: POINT) -> Option<HWND> {
    let h = unsafe { WindowFromPoint(pt) };
    if h.is_invalid() {
        return None;
    }
    let root = unsafe { GetAncestor(h, GA_ROOT) };
    (!root.is_invalid()).then_some(root)
}

/// `WM_NCHITTEST` with a short timeout; 0 (HTNOWHERE) on failure or a hung target.
fn hit_test(root: HWND, pt: POINT) -> u32 {
    // Our process is per-monitor-DPI aware; convert for DPI-unaware/system-aware targets.
    let mut p = pt;
    unsafe {
        let _ = PhysicalToLogicalPointForPerMonitorDPI(Some(root), &mut p);
    }
    let lparam = ((p.y as u16 as u32) << 16) | (p.x as u16 as u32);
    let mut result: usize = 0;
    let ok = unsafe {
        SendMessageTimeoutW(
            root,
            WM_NCHITTEST,
            WPARAM(0),
            LPARAM(lparam as i32 as isize),
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            HIT_TEST_TIMEOUT_MS,
            Some(&mut result),
        )
    };
    if ok.0 == 0 { 0 } else { result as u32 }
}

fn fire(hwnd: Hwnd, kind: Kind) {
    let target = TARGET.load(Ordering::Relaxed);
    if target != 0 {
        unsafe {
            let _ = PostMessageW(
                Some(hwnd_from(target)),
                WM_APP_PREEMPT,
                WPARAM(hwnd as usize),
                LPARAM(kind as isize),
            );
        }
    }
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let mouse_on = MOUSE_ON.load(Ordering::Relaxed);
    if code == HC_ACTION as i32 && (mouse_on || LOCK_ON.load(Ordering::Relaxed)) {
        let msg = wparam.0 as u32;
        // SAFETY: for WH_MOUSE_LL, lParam points to an MSLLHOOKSTRUCT.
        let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
        if info.dwExtraInfo == INJECTED {
            // Our own replayed click or drag start.
            return unsafe { CallNextHookEx(None, code, wparam, lparam) };
        }
        if msg == WM_MOUSEMOVE {
            let verdict = RECOGNIZER.with(|r| {
                let Ok(mut r) = r.try_borrow_mut() else {
                    return Verdict::Pass;
                };
                if !r.wants_moves() {
                    return Verdict::Pass;
                }
                r.moved(Point::new(info.pt.x, info.pt.y), drag_distance())
            });
            if let Verdict::DragRestore(h) = verdict {
                fire(h, Kind::DragRestore);
            }
        } else if msg == WM_LBUTTONDOWN || msg == WM_LBUTTONUP {
            LEFT_HELD.store(msg == WM_LBUTTONDOWN, Ordering::Relaxed);
            // The window to get ready for an animation: a maximize gesture may follow.
            let mut prepare: Option<Hwnd> = None;
            let verdict = RECOGNIZER.with(|r| {
                let Ok(mut r) = r.try_borrow_mut() else {
                    return Verdict::Pass;
                };
                let dbl = DoubleClick {
                    time_ms: unsafe { GetDoubleClickTime() },
                    cx: unsafe { GetSystemMetrics(SM_CXDOUBLECLK) },
                    cy: unsafe { GetSystemMetrics(SM_CYDOUBLECLK) },
                };
                if msg == WM_LBUTTONDOWN {
                    let press = match root_at(info.pt) {
                        Some(root) => {
                            let candidate = !PAUSED.load(Ordering::Relaxed)
                                && window::is_trackable(root)
                                && !window::is_zoomed(root);
                            let eligible = candidate && mouse_on;
                            let locked = candidate && is_locked(root);
                            Press {
                                root: hwnd_key(root),
                                hit: if eligible || locked { hit_test(root, info.pt) } else { 0 },
                                bypass: bypass_held(),
                                pt: Point::new(info.pt.x, info.pt.y),
                                time: info.time,
                                eligible,
                                locked,
                            }
                        }
                        None => Press {
                            root: 0,
                            hit: 0,
                            pt: Point::new(info.pt.x, info.pt.y),
                            time: info.time,
                            eligible: false,
                            bypass: false,
                            locked: false,
                        },
                    };
                    let verdict = r.press(press, dbl);
                    if mouse_on {
                        prepare = r.pressing_max_button();
                    }
                    verdict
                } else {
                    let verdict = r.release(|root| {
                        root_at(info.pt).is_some_and(|h| hwnd_key(h) == root)
                            && hit_test(hwnd_from(root), info.pt) == HT_MAXBUTTON
                    });
                    if mouse_on {
                        prepare = r.first_caption_click(Point::new(info.pt.x, info.pt.y), info.time, dbl);
                    }
                    verdict
                }
            });
            if let Some(h) = prepare {
                fire(h, Kind::Prepare);
            }
            match verdict {
                Verdict::Fire(h, kind) => fire(h, kind),
                Verdict::Notice(h) => fire(h, Kind::Bypassed),
                // Inject after returning from the hook, not from inside it.
                Verdict::ReplayClick => unsafe {
                    let _ = PostThreadMessageW(GetCurrentThreadId(), WM_APP_CLICK, WPARAM(0), LPARAM(0));
                },
                _ => {}
            }
            if verdict.swallows() {
                return LRESULT(1);
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && WIN_UP_ON.load(Ordering::Relaxed) {
        let msg = wparam.0 as u32;
        let down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
        let up = msg == WM_KEYUP || msg == WM_SYSKEYUP;
        if down || up {
            // SAFETY: for WH_KEYBOARD_LL, lParam points to a KBDLLHOOKSTRUCT.
            let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
            let vk = info.vkCode as u16;
            let mut prepare: Option<Hwnd> = None;
            let verdict = RECOGNIZER.with(|r| {
                let Ok(mut r) = r.try_borrow_mut() else {
                    return Verdict::Pass;
                };
                if r.win_goes_down(vk, down) && !PAUSED.load(Ordering::Relaxed) {
                    // Win+Up may follow: get the active window's picture ready.
                    let fg = unsafe { GetForegroundWindow() };
                    if !fg.is_invalid() {
                        let root = unsafe { GetAncestor(fg, GA_ROOT) };
                        if window::is_trackable(root) && !window::is_iconic(root) {
                            prepare = Some(hwnd_key(root));
                        }
                    }
                }
                r.key(vk, down, || {
                    if PAUSED.load(Ordering::Relaxed) {
                        return None;
                    }
                    let kind = win_up_action(
                        key_held(VK_SHIFT),
                        key_held(VK_CONTROL),
                        key_held(VK_MENU),
                        bypass_modifier(),
                        WIN_UP_BYPASS_ON.load(Ordering::Relaxed),
                    )?;
                    let fg = unsafe { GetForegroundWindow() };
                    if fg.is_invalid() {
                        return None;
                    }
                    let root = unsafe { GetAncestor(fg, GA_ROOT) };
                    (window::is_trackable(root) && !window::is_zoomed(root) && !window::is_iconic(root))
                        .then(|| (hwnd_key(root), kind))
                })
            });
            if let Some(h) = prepare {
                fire(h, Kind::Prepare);
            }
            match verdict {
                Verdict::Fire(h, kind) => {
                    fire(h, kind);
                    // Tap the mask key right away: apps watching for a lone, held Win key
                    // (PowerToys Shortcut Guide, the Start menu) must see that Win was
                    // combined with another key, as they would with a native Win+Up.
                    unsafe {
                        let _ = PostThreadMessageW(GetCurrentThreadId(), WM_APP_MASK, WPARAM(0), LPARAM(0));
                    }
                }
                // Inject after returning from the hook, not from inside it.
                Verdict::ReplayWinRelease(win_vk) => unsafe {
                    let _ = PostThreadMessageW(GetCurrentThreadId(), WM_APP_MASK, WPARAM(win_vk as usize), LPARAM(0));
                },
                _ => {}
            }
            if verdict.swallows() {
                return LRESULT(1);
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// Inject left-button input, marked so our own hook lets it through.
fn inject_left(events: &[MOUSE_EVENT_FLAGS]) {
    let inputs: Vec<INPUT> = events
        .iter()
        .map(|&flags| INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: 0,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: INJECTED,
                },
            },
        })
        .collect();
    unsafe {
        SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
    }
}

/// Press the left button (at the cursor) on behalf of the user, who is physically
/// holding it: after a drag-restore, this starts the window's own move loop.
pub fn inject_left_down() {
    inject_left(&[MOUSEEVENTF_LEFTDOWN]);
}

/// Release the left button (when the user let go while we were injecting the press).
pub fn inject_left_up() {
    inject_left(&[MOUSEEVENTF_LEFTUP]);
}

/// Tap an unassigned key, then (when `win_vk` is non-zero) release the Win key we
/// swallowed. Anything watching Win sees it combined with another key, so neither the
/// Start menu nor "hold Win" features (PowerToys Shortcut Guide) trigger.
fn inject_mask_and_win_release(win_vk: u16) {
    let key = |vk: u16, flags| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    let mut inputs = vec![key(VK_MASK, KEYBD_EVENT_FLAGS(0)), key(VK_MASK, KEYEVENTF_KEYUP)];
    if win_vk != 0 {
        inputs.push(key(win_vk, KEYEVENTF_KEYUP | KEYEVENTF_EXTENDEDKEY));
    }
    unsafe {
        SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
    }
}

/// The running hook thread; stops (and unhooks) on drop.
pub struct InputHooks {
    thread_id: u32,
    handle: Option<JoinHandle<()>>,
}

impl InputHooks {
    /// Start the hook thread. `target` receives [`WM_APP_PREEMPT`].
    pub fn start(target: HWND) -> Option<Self> {
        TARGET.store(hwnd_key(target), Ordering::Relaxed);
        let (tx, rx) = mpsc::channel::<Result<u32, String>>();
        let handle = std::thread::Builder::new()
            .name("fzm-input-hooks".into())
            .spawn(move || {
                let hinstance = unsafe { GetModuleHandleW(None) }.ok().map(|m| m.into());
                let hooks: Result<Vec<HHOOK>, String> = (|| {
                    let mouse = unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), hinstance, 0) }
                        .map_err(|e| format!("WH_MOUSE_LL: {e}"))?;
                    match unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), hinstance, 0) } {
                        Ok(kb) => Ok(vec![mouse, kb]),
                        Err(e) => {
                            unsafe {
                                let _ = UnhookWindowsHookEx(mouse);
                            }
                            Err(format!("WH_KEYBOARD_LL: {e}"))
                        }
                    }
                })();
                let hooks = match hooks {
                    Ok(h) => {
                        let _ = tx.send(Ok(unsafe { GetCurrentThreadId() }));
                        h
                    }
                    Err(e) => {
                        let _ = tx.send(Err(e));
                        return;
                    }
                };
                let mut msg = MSG::default();
                while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
                    if msg.message == WM_APP_MASK {
                        inject_mask_and_win_release(msg.wParam.0 as u16);
                        continue;
                    }
                    if msg.message == WM_APP_CLICK {
                        inject_left(&[MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP]);
                        continue;
                    }
                    unsafe {
                        DispatchMessageW(&msg);
                    }
                }
                for h in hooks {
                    unsafe {
                        let _ = UnhookWindowsHookEx(h);
                    }
                }
            })
            .ok()?;
        match rx.recv() {
            Ok(Ok(thread_id)) => Some(Self {
                thread_id,
                handle: Some(handle),
            }),
            Ok(Err(e)) => {
                tracing::warn!(
                    error = e,
                    "could not install input hooks; maximize flash prevention disabled"
                );
                let _ = handle.join();
                None
            }
            Err(_) => None,
        }
    }
}

impl Drop for InputHooks {
    fn drop(&mut self) {
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DBL: DoubleClick = DoubleClick {
        time_ms: 500,
        cx: 4,
        cy: 4,
    };
    const W: Hwnd = 0x100;

    fn press(hit: u32, x: i32, time: u32) -> Press {
        Press {
            root: W,
            hit,
            pt: Point::new(x, 10),
            time,
            eligible: true,
            bypass: false,
            locked: false,
        }
    }

    #[test]
    fn max_button_click_fires_on_release_over_button() {
        let mut r = Recognizer::default();
        assert_eq!(r.press(press(HT_MAXBUTTON, 50, 0), DBL), Verdict::Swallow);
        assert!(r.release_needs_hit_test());
        assert_eq!(r.release(|h| h == W), Verdict::Fire(W, Kind::MaxButton));
        // Next release has nothing pending.
        assert_eq!(r.release(|_| true), Verdict::Pass);
    }

    #[test]
    fn max_button_release_elsewhere_cancels() {
        let mut r = Recognizer::default();
        r.press(press(HT_MAXBUTTON, 50, 0), DBL);
        assert_eq!(
            r.release(|_| false),
            Verdict::Swallow,
            "release still swallowed (its press was)"
        );
    }

    #[test]
    fn caption_double_click_detection() {
        let mut r = Recognizer::default();
        assert_eq!(r.press(press(HT_CAPTION, 50, 1000), DBL), Verdict::Pass);
        assert_eq!(r.release(|_| unreachable!()), Verdict::Pass);
        assert_eq!(r.press(press(HT_CAPTION, 51, 1200), DBL), Verdict::Swallow);
        assert!(!r.release_needs_hit_test());
        assert_eq!(
            r.release(|_| unreachable!()),
            Verdict::Fire(W, Kind::CaptionDoubleClick)
        );
        // A third click starts over (not a second double-click).
        assert_eq!(r.press(press(HT_CAPTION, 51, 1300), DBL), Verdict::Pass);
    }

    #[test]
    fn gestures_announce_themselves_early() {
        // Maximize button: known at the press, before the release maximizes.
        let mut r = Recognizer::default();
        assert_eq!(r.pressing_max_button(), None);
        r.press(press(HT_MAXBUTTON, 50, 0), DBL);
        assert_eq!(r.pressing_max_button(), Some(W));
        r.release(|_| true);
        assert_eq!(r.pressing_max_button(), None);
        // Bypass held: Windows maximizes natively, nothing to prepare.
        let mut bypass = press(HT_MAXBUTTON, 50, 0);
        bypass.bypass = true;
        r.press(bypass, DBL);
        assert_eq!(r.pressing_max_button(), None);

        // Title bar: a plain first click may become a double-click.
        let mut r = Recognizer::default();
        r.press(press(HT_CAPTION, 50, 1000), DBL);
        r.release(|_| unreachable!());
        assert_eq!(r.first_caption_click(Point::new(51, 10), 1080, DBL), Some(W));
        // Released elsewhere (a drag) or too late: no.
        assert_eq!(r.first_caption_click(Point::new(300, 10), 1080, DBL), None);
        assert_eq!(r.first_caption_click(Point::new(51, 10), 1600, DBL), None);
        // The release that completes a double-click: no (it maximizes right away).
        r.press(press(HT_CAPTION, 51, 1200), DBL);
        r.release(|_| unreachable!());
        assert_eq!(r.first_caption_click(Point::new(51, 10), 1250, DBL), None);
        // Clicks elsewhere in the window: no.
        let mut r = Recognizer::default();
        r.press(press(5, 50, 1000), DBL);
        r.release(|_| unreachable!());
        assert_eq!(r.first_caption_click(Point::new(50, 10), 1050, DBL), None);
    }

    #[test]
    fn caption_clicks_too_slow_far_or_different_window_are_not_double() {
        let mut r = Recognizer::default();
        r.press(press(HT_CAPTION, 50, 1000), DBL);
        assert_eq!(r.press(press(HT_CAPTION, 50, 1600), DBL), Verdict::Pass, "too slow");
        assert_eq!(r.press(press(HT_CAPTION, 60, 1700), DBL), Verdict::Pass, "too far");
        let mut other = press(HT_CAPTION, 60, 1800);
        other.root = 0x200;
        assert_eq!(r.press(other, DBL), Verdict::Pass, "different window");
        // Tick-count wrap-around is handled.
        let mut r = Recognizer::default();
        r.press(press(HT_CAPTION, 50, u32::MAX - 100), DBL);
        assert_eq!(r.press(press(HT_CAPTION, 50, 100), DBL), Verdict::Swallow);
    }

    #[test]
    fn click_elsewhere_between_breaks_double_click() {
        let mut r = Recognizer::default();
        r.press(press(HT_CAPTION, 50, 1000), DBL);
        r.press(press(1 /* HTCLIENT */, 50, 1100), DBL);
        assert_eq!(r.press(press(HT_CAPTION, 50, 1200), DBL), Verdict::Pass);
    }

    #[test]
    fn ineligible_presses_pass_through() {
        let mut r = Recognizer::default();
        let mut p = press(HT_MAXBUTTON, 50, 0);
        p.eligible = false; // maximized window, Shift held, paused...
        assert_eq!(r.press(p, DBL), Verdict::Pass);
        assert_eq!(r.release(|_| true), Verdict::Pass);
        // An ineligible caption press also resets double-click tracking.
        r.press(press(HT_CAPTION, 50, 1000), DBL);
        let mut p = press(HT_CAPTION, 50, 1100);
        p.eligible = false;
        assert_eq!(r.press(p, DBL), Verdict::Pass);
        assert_eq!(r.press(press(HT_CAPTION, 50, 1200), DBL), Verdict::Pass);
    }

    #[test]
    fn win_press_announces_a_possible_win_up() {
        let mut r = Recognizer::default();
        assert!(!r.win_goes_down(VK_UP.0, true), "not a Win key");
        assert!(r.win_goes_down(VK_LWIN.0, true));
        r.key(VK_LWIN.0, true, || None);
        assert!(!r.win_goes_down(VK_LWIN.0, true), "auto-repeat while held");
        assert!(!r.win_goes_down(VK_RWIN.0, true), "the other Win key while one is held");
        assert!(!r.win_goes_down(VK_LWIN.0, false), "release");
        r.key(VK_LWIN.0, false, || None);
        assert!(r.win_goes_down(VK_RWIN.0, true), "a new press");
    }

    #[test]
    fn win_up_is_swallowed_with_repeats_and_release() {
        let mut r = Recognizer::default();
        assert_eq!(r.key(VK_UP.0, true, || panic!("no Win held")), Verdict::Pass);
        assert_eq!(r.key(VK_UP.0, false, || None), Verdict::Pass);
        assert_eq!(r.key(VK_LWIN.0, true, || None), Verdict::Pass);
        assert_eq!(
            r.key(VK_UP.0, true, || Some((W, Kind::WinUp))),
            Verdict::Fire(W, Kind::WinUp)
        );
        assert_eq!(r.key(VK_UP.0, true, || panic!("repeat")), Verdict::Swallow);
        assert_eq!(r.key(VK_UP.0, false, || None), Verdict::Swallow);
        // The Win release is swallowed for replay (behind a mask key) exactly once...
        assert_eq!(r.key(VK_LWIN.0, false, || None), Verdict::ReplayWinRelease(VK_LWIN.0));
        // ...and the replayed release passes.
        assert_eq!(r.key(VK_LWIN.0, false, || None), Verdict::Pass);
        assert_eq!(r.key(VK_UP.0, true, || panic!("Win released")), Verdict::Pass);
    }

    #[test]
    fn win_release_is_masked_even_when_keys_arrive_in_one_burst() {
        // Win down, Up down, Up up, Win up with no gap (fast typists, injected input).
        let mut r = Recognizer::default();
        assert_eq!(r.key(VK_RWIN.0, true, || None), Verdict::Pass);
        assert_eq!(
            r.key(VK_UP.0, true, || Some((W, Kind::WinUp))),
            Verdict::Fire(W, Kind::WinUp)
        );
        assert_eq!(r.key(VK_UP.0, false, || None), Verdict::Swallow);
        assert_eq!(r.key(VK_RWIN.0, false, || None), Verdict::ReplayWinRelease(VK_RWIN.0));
        // A plain Win tap afterwards is untouched (Start menu works normally).
        assert_eq!(r.key(VK_LWIN.0, true, || None), Verdict::Pass);
        assert_eq!(r.key(VK_LWIN.0, false, || None), Verdict::Pass);
    }

    #[test]
    fn win_up_not_intercepted_when_declined() {
        let mut r = Recognizer::default();
        r.key(VK_RWIN.0, true, || None);
        assert_eq!(r.key(VK_UP.0, true, || None), Verdict::Pass);
        assert_eq!(r.key(VK_UP.0, false, || None), Verdict::Pass);
        assert_eq!(r.key(0x41, true, || panic!()), Verdict::Pass);
    }

    #[test]
    fn bypass_modifier_clicks_pass_through_with_a_notice() {
        let mut r = Recognizer::default();
        let mut p = press(HT_MAXBUTTON, 50, 0);
        p.bypass = true;
        assert_eq!(r.press(p, DBL), Verdict::Notice(W));
        assert!(!Verdict::Notice(W).swallows());
        assert_eq!(r.release(|_| unreachable!()), Verdict::Pass, "nothing pending");
        // Double-click: first press records, second (bypass) press notifies.
        let mut first = press(HT_CAPTION, 50, 1000);
        first.bypass = true;
        assert_eq!(r.press(first, DBL), Verdict::Pass);
        let mut second = press(HT_CAPTION, 50, 1100);
        second.bypass = true;
        assert_eq!(r.press(second, DBL), Verdict::Notice(W));
        assert_eq!(r.release(|_| unreachable!()), Verdict::Pass);
    }

    #[test]
    fn win_up_modifier_matrix() {
        use BypassModifier::*;
        let none = |b| win_up_action(false, false, false, b, true);
        assert_eq!(none(Shift), Some(Kind::WinUp));
        assert_eq!(none(None), Some(Kind::WinUp));
        // Win+Shift+Up with the default bypass -> full maximize.
        assert_eq!(win_up_action(true, false, false, Shift, true), Some(Kind::WinUpFull));
        // ...or left to Windows (stretch vertically) when the bypass is disabled.
        assert_eq!(win_up_action(true, false, false, Shift, false), Option::None);
        // Bypass on Ctrl: Win+Ctrl+Up is the bypass; Win+Shift+Up is left to Windows.
        assert_eq!(win_up_action(false, true, false, Ctrl, true), Some(Kind::WinUpFull));
        assert_eq!(win_up_action(true, false, false, Ctrl, true), Option::None);
        // Bypass "none": any modifier means "not ours".
        assert_eq!(win_up_action(true, false, false, None, true), Option::None);
        // Extra modifiers on top of the bypass: not ours.
        assert_eq!(win_up_action(true, true, false, Shift, true), Option::None);
        assert_eq!(win_up_action(true, false, true, Alt, true), Option::None);
        assert_eq!(win_up_action(false, false, true, Alt, true), Some(Kind::WinUpFull));
    }

    #[test]
    fn win_bypass_up_is_swallowed_like_win_up() {
        let mut r = Recognizer::default();
        r.key(VK_LWIN.0, true, || Option::None);
        assert_eq!(
            r.key(VK_UP.0, true, || Some((W, Kind::WinUpFull))),
            Verdict::Fire(W, Kind::WinUpFull)
        );
        assert_eq!(r.key(VK_UP.0, false, || Option::None), Verdict::Swallow);
        assert_eq!(
            r.key(VK_LWIN.0, false, || Option::None),
            Verdict::ReplayWinRelease(VK_LWIN.0)
        );
    }

    #[test]
    fn kind_roundtrip() {
        for k in [
            Kind::MaxButton,
            Kind::CaptionDoubleClick,
            Kind::WinUp,
            Kind::WinUpFull,
            Kind::Bypassed,
            Kind::DragRestore,
        ] {
            assert_eq!(Kind::from_raw(k as isize), Some(k));
        }
        assert_eq!(Kind::from_raw(0), None);
    }

    // --- Locked (zone-maximized) windows ---

    const DRAG: (i32, i32) = (4, 4);
    const HT_LEFT: u32 = 10;
    const HT_BOTTOMRIGHT: u32 = 17;

    fn locked(hit: u32, x: i32, time: u32) -> Press {
        Press {
            locked: true,
            ..press(hit, x, time)
        }
    }

    #[test]
    fn locked_window_edges_do_not_resize() {
        let mut r = Recognizer::default();
        for hit in [HT_LEFT, HT_BOTTOMRIGHT, 4] {
            assert_eq!(
                r.press(locked(hit, 50, 0), DBL),
                Verdict::Swallow,
                "press on border {hit}"
            );
            assert_eq!(r.release(|_| false), Verdict::Swallow, "and its release");
        }
        // An unlocked window resizes as usual.
        assert_eq!(r.press(press(HT_LEFT, 50, 0), DBL), Verdict::Pass);
        assert_eq!(r.release(|_| false), Verdict::Pass);
        // The bypass key unlocks a locked window for that press.
        let p = Press {
            bypass: true,
            ..locked(HT_LEFT, 50, 0)
        };
        assert_eq!(r.press(p, DBL), Verdict::Pass);
    }

    #[test]
    fn locked_title_bar_click_is_replayed_and_drag_restores() {
        let mut r = Recognizer::default();
        // Press is held back; a tiny wobble isn't a drag; releasing replays the click.
        assert_eq!(r.press(locked(HT_CAPTION, 50, 0), DBL), Verdict::Swallow);
        assert!(r.wants_moves());
        assert_eq!(r.moved(Point::new(51, 11), DRAG), Verdict::Pass);
        assert_eq!(r.release(|_| false), Verdict::ReplayClick);
        assert!(!r.wants_moves());
        // Press, then move out of the drag rectangle: drag to restore (moves pass through),
        // and the release then ends the window's own move loop normally.
        assert_eq!(r.press(locked(HT_CAPTION, 300, 5000), DBL), Verdict::Swallow);
        assert_eq!(r.moved(Point::new(310, 10), DRAG), Verdict::DragRestore(W));
        assert!(!Verdict::DragRestore(W).swallows());
        assert!(!r.wants_moves());
        assert_eq!(r.release(|_| false), Verdict::Pass);
    }

    #[test]
    fn locked_title_bar_drag_starts_where_windows_does() {
        // As measured on a truly maximized window (Windows 11, drag distance 4): it stays
        // maximized up to 3 pixels right or down and 4 left or up, and restores beyond.
        let held = |dx: i32, dy: i32| {
            let mut r = Recognizer::default();
            assert_eq!(r.press(locked(HT_CAPTION, 100, 0), DBL), Verdict::Swallow);
            r.moved(Point::new(100 + dx, 10 + dy), DRAG) == Verdict::Pass
        };
        for (dx, dy) in [(3, 0), (-4, 0), (0, 3), (0, -4), (3, 3), (-4, -4)] {
            assert!(held(dx, dy), "({dx}, {dy}) is still a click");
        }
        for (dx, dy) in [(4, 0), (-5, 0), (0, 4), (0, -5), (4, -4)] {
            assert!(!held(dx, dy), "({dx}, {dy}) starts a drag");
        }
        // Wobbling back and forth inside the rectangle never starts a drag.
        let mut r = Recognizer::default();
        r.press(locked(HT_CAPTION, 100, 0), DBL);
        for x in [101, 103, 97, 96, 102, 100] {
            assert_eq!(r.moved(Point::new(x, 12), DRAG), Verdict::Pass);
        }
        assert_eq!(r.release(|_| false), Verdict::ReplayClick);
        // A larger drag distance in Windows' settings is followed.
        assert_eq!(r.press(locked(HT_CAPTION, 100, 5000), DBL), Verdict::Swallow);
        assert_eq!(r.moved(Point::new(107, 10), (8, 8)), Verdict::Pass);
        assert_eq!(r.moved(Point::new(108, 10), (8, 8)), Verdict::DragRestore(W));
    }

    #[test]
    fn locked_window_double_click_still_toggles() {
        let mut r = Recognizer::default();
        assert_eq!(r.press(locked(HT_CAPTION, 50, 0), DBL), Verdict::Swallow);
        assert_eq!(r.release(|_| false), Verdict::ReplayClick);
        assert_eq!(r.press(locked(HT_CAPTION, 51, 200), DBL), Verdict::Swallow);
        assert_eq!(r.release(|_| false), Verdict::Fire(W, Kind::CaptionDoubleClick));
    }

    #[test]
    fn lock_works_with_mouse_interception_off() {
        // Locked but not eligible for interception (preempt_mouse_maximize = false): the
        // lock still applies; the maximize button and double-clicks are left to Windows.
        let mut r = Recognizer::default();
        let p = |hit, x, time| Press {
            eligible: false,
            ..locked(hit, x, time)
        };
        assert_eq!(r.press(p(HT_MAXBUTTON, 50, 0), DBL), Verdict::Pass);
        assert_eq!(r.press(p(HT_LEFT, 50, 0), DBL), Verdict::Swallow);
        assert_eq!(r.release(|_| false), Verdict::Swallow);
        assert_eq!(r.press(p(HT_CAPTION, 50, 1000), DBL), Verdict::Swallow);
        assert_eq!(r.release(|_| false), Verdict::ReplayClick);
        assert_eq!(
            r.press(p(HT_CAPTION, 50, 1100), DBL),
            Verdict::Swallow,
            "no double-click: held again"
        );
    }

    #[test]
    fn resize_hit_codes() {
        for hit in [4, 10, 11, 12, 13, 14, 15, 16, 17] {
            assert!(is_resize_hit(hit));
        }
        for hit in [0, 1, 2, 3, 8, 9, 18, 20] {
            assert!(!is_resize_hit(hit));
        }
    }
}
