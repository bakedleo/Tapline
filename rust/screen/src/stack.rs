//! One stack of popup windows together with other apps (Porchlight's camera windows): nobody covers anybody,
//! and there is no leader. Each window in it says in properties of its own where it belongs; each app works
//! out the whole stack by the same rules, and moves only its own windows. The rules: docs/popup-stack.md.
//!
//! [`stack_rects`] and [`drop_slot`] come from Porchlight (src/core/placement.rs, MIT License, Copyright (c)
//! 2026 Porchlight contributors) and have to give the same places as there.

use crate::monitors::Monitor;
use crate::place::{self, GAP, size_of};
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetPropW, IsWindowVisible, PostMessageW, RegisterWindowMessageW, RemovePropW, SetPropW,
};
use windows_core::{BOOL, PCWSTR, w};

const VERSION: PCWSTR = w!("PopupStack.Version");
const ORDER: PCWSTR = w!("PopupStack.Order");
const CORNER: PCWSTR = w!("PopupStack.Corner");
const MONITOR: PCWSTR = w!("PopupStack.Monitor");
const SIZE: PCWSTR = w!("PopupStack.Size");
/// Between the orders of two windows, so that others fit in between.
const STEP: u64 = 1 << 20;
/// So near to a free place, in units of 1/96 inch, a dropped window goes there.
const REACH: i32 = 48;
/// More aren't looked at: anybody can make windows with these properties.
const MAX_MEMBERS: usize = 200;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Corner {
    TopLeft = 1,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl Corner {
    /// None: the centre, which has no stack.
    pub fn of(corner: place::Corner) -> Option<Self> {
        match corner {
            place::Corner::TopLeft => Some(Self::TopLeft),
            place::Corner::TopRight => Some(Self::TopRight),
            place::Corner::BottomLeft => Some(Self::BottomLeft),
            place::Corner::BottomRight => Some(Self::BottomRight),
            place::Corner::Centre => None,
        }
    }
}

/// What a window in a stack tells the others. No value is ever 0: that's the same as none at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Values {
    /// the lowest is the nearest to the corner
    pub order: u64,
    corner: u64,
    monitor: u64,
    size: u64,
}

fn pair(high: u32, low: u32) -> u64 {
    u64::from(high) << 32 | u64::from(low)
}

/// The upper left end of the screen. The top bits are turned, so that 0, 0 isn't 0.
fn monitor_value(monitor: &Monitor) -> u64 {
    const TOP: u32 = 1 << 31;
    pair(monitor.area.left as u32 ^ TOP, monitor.area.top as u32 ^ TOP)
}

impl Values {
    pub fn new(order: u64, corner: Corner, monitor: &Monitor, (width, height): (i32, i32)) -> Self {
        let size = pair(width.max(1) as u32, height.max(1) as u32);
        Self { order: order.max(1), corner: corner as u64, monitor: monitor_value(monitor), size }
    }

    /// Width and height; what is impossible gets the largest number, and is limited with the places.
    fn size(&self) -> (i32, i32) {
        let side = |value: u64| i32::try_from(value & 0xFFFF_FFFF).unwrap_or(i32::MAX);
        (side(self.size >> 32), side(self.size))
    }
}

/// A window of somebody in our stack.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Member {
    pub order: u64,
    pub window: u64,
    pub size: (i32, i32),
}

/// One corner of a screen.
#[derive(Clone, Debug)]
pub struct Stack {
    corner: Corner,
    monitor: u64,
    work: RECT,
    gap: i32,
    reach: i32,
    /// in their order, without our own window
    others: Vec<Member>,
}

impl Stack {
    /// As it is now. `own`: our window, which doesn't count.
    pub fn look(corner: Corner, monitor: &Monitor, own: HWND) -> Self {
        let mut stack = Self::empty(corner, monitor);
        for window in stacked_windows() {
            if window != own && stack.others.len() < MAX_MEMBERS {
                stack.add(window.0 as usize as u64, read(window));
            }
        }
        stack.others.sort_unstable();
        stack
    }

    fn empty(corner: Corner, monitor: &Monitor) -> Self {
        let scaled = |units: i32| units * monitor.dpi as i32 / 96;
        Self {
            corner,
            monitor: monitor_value(monitor),
            work: monitor.work,
            gap: scaled(GAP),
            reach: scaled(REACH),
            others: Vec::new(),
        }
    }

    fn add(&mut self, window: u64, values: Values) {
        let (width, height) = values.size();
        let is_ours = (values.corner, values.monitor) == (self.corner as u64, self.monitor);
        if is_ours && values.order != 0 && width > 0 && height > 0 {
            self.others.push(Member { order: values.order, window, size: values.size() });
        }
    }

    /// Of a window that comes to its end.
    pub fn end(&self) -> u64 {
        // SAFETY: a call without requirements
        self.end_at(unsafe { GetTickCount64() })
    }

    fn end_at(&self, tick: u64) -> u64 {
        let last = self.others.last().map_or(0, |member| member.order.saturating_add(STEP));
        tick.saturating_mul(STEP).max(last).max(1)
    }

    /// Where our window belongs with this order.
    pub fn place(&self, own: HWND, order: u64, size: (i32, i32)) -> RECT {
        let own = Member { order, window: own.0 as usize as u64, size };
        let at = self.others.partition_point(|member| *member < own);
        self.rect_at(at, size)
    }

    fn rect_at(&self, at: usize, size: (i32, i32)) -> RECT {
        let mut sizes: Vec<_> = self.others.iter().map(|member| member.size).collect();
        sizes.insert(at, size);
        stack_rects(&self.work, self.corner, &sizes, self.gap)[at]
    }

    /// Where a window that is dropped here comes in: how many are before it, and its place. None: it's too
    /// far away from the stack.
    pub fn drop_slot(&self, dragged: &RECT, size: (i32, i32)) -> Option<(usize, RECT)> {
        let middle = |rect: &RECT| {
            (i64::from(rect.left) + i64::from(rect.right), i64::from(rect.top) + i64::from(rect.bottom))
        };
        let (x, y) = middle(dragged);
        let slots = (0..=self.others.len()).map(|at| (at, self.rect_at(at, size)));
        let (at, slot) = slots.min_by_key(|(_, slot)| {
            let (slot_x, slot_y) = middle(slot);
            (slot_x - x).pow(2) + (slot_y - y).pow(2)
        })?;
        (distance(&slot, dragged) <= self.reach).then_some((at, slot))
    }

    /// The order for this place; for the next one if there is no number left between its neighbours.
    /// `old`: what it had, if it was in the stack before.
    pub fn order_at(&self, at: usize, old: Option<u64>) -> u64 {
        // (the same place as before)
        let is_between = |order: &u64| {
            let is_after = at == 0 || self.others[at - 1].order < *order;
            is_after && self.others.get(at).is_none_or(|next| *order < next.order)
        };
        if let Some(order) = old.filter(is_between) {
            return order;
        }
        let free = (at..self.others.len()).find_map(|at| {
            let next = self.others[at].order;
            let Some(before) = at.checked_sub(1).map(|at| self.others[at].order) else {
                return next.checked_sub(STEP).filter(|order| *order > 0);
            };
            (next - before >= 2).then(|| before + (next - before) / 2)
        });
        free.unwrap_or_else(|| self.end())
    }
}

/// Where the windows of a stack go: the first one in the corner, the next ones away from it, and when a
/// column is full, a new one beside it, as wide as the widest of the one before.
fn stack_rects(work: &RECT, corner: Corner, sizes: &[(i32, i32)], gap: i32) -> Vec<RECT> {
    let (width, height) = size_of(work);
    let (inner_width, inner_height) = ((width - 2 * gap).max(1), (height - 2 * gap).max(1));
    let (mut beside, mut column, mut along) = (0, 0, 0);
    let place = |&(width, height): &(i32, i32)| {
        let (width, height) = (width.clamp(1, inner_width), height.clamp(1, inner_height));
        if along > 0 && along + height > inner_height {
            beside += column + gap;
            column = 0;
            along = 0;
        }
        // over the edge: from the beginning (better one over the other than out of sight)
        if beside + width > inner_width {
            beside = 0;
        }
        let left = match corner {
            Corner::TopLeft | Corner::BottomLeft => work.left + gap + beside,
            Corner::TopRight | Corner::BottomRight => work.right - gap - beside - width,
        };
        let top = match corner {
            Corner::TopLeft | Corner::TopRight => work.top + gap + along,
            Corner::BottomLeft | Corner::BottomRight => work.bottom - gap - along - height,
        };
        along += height + gap;
        column = column.max(width);
        RECT { left, top, right: left + width, bottom: top + height }
    };
    sizes.iter().map(place).collect()
}

/// Between the edges of two windows; 0 if they touch.
fn distance(a: &RECT, b: &RECT) -> i32 {
    let x = (b.left - a.right).max(a.left - b.right).max(0);
    let y = (b.top - a.bottom).max(a.top - b.bottom).max(0);
    f64::from(x).hypot(f64::from(y)).round() as i32
}

// --- what the windows say ---

/// Something in a stack is new: look again. (0 if Windows has no more numbers: then there is only the timer.)
pub fn changed_message() -> u32 {
    static NUMBER: std::sync::LazyLock<u32> =
        // SAFETY: a call with a valid string
        std::sync::LazyLock::new(|| unsafe { RegisterWindowMessageW(w!("PopupStack.Changed")) });
    *NUMBER
}

fn property(window: HWND, name: PCWSTR) -> u64 {
    // SAFETY: a call with a valid string; the value is only a number for us
    unsafe { GetPropW(window, name) }.0 as usize as u64
}

fn read(window: HWND) -> Values {
    Values {
        order: property(window, ORDER),
        corner: property(window, CORNER),
        monitor: property(window, MONITOR),
        size: property(window, SIZE),
    }
}

/// The visible windows which say that they are in a stack.
fn stacked_windows() -> Vec<HWND> {
    unsafe extern "system" fn collect(window: HWND, list: LPARAM) -> BOOL {
        // SAFETY: the list below, which waits meanwhile
        unsafe {
            if IsWindowVisible(window).as_bool() && property(window, VERSION) != 0 {
                (*(list.0 as *mut Vec<HWND>)).push(window);
            }
        }
        true.into()
    }
    let mut list: Vec<HWND> = Vec::new();
    // SAFETY: the list lives longer than the call
    let _ = unsafe { EnumWindows(Some(collect), LPARAM(&raw mut list as isize)) };
    list
}

/// Our window is in a stack, or has other values there.
pub fn publish(window: HWND, values: &Values) {
    // SAFETY: calls about our own window, with valid strings; the values are numbers, not handles.
    // (Without its version nobody reads the half of them.)
    unsafe {
        let _ = RemovePropW(window, VERSION);
        let all =
            [(ORDER, values.order), (CORNER, values.corner), (MONITOR, values.monitor), (SIZE, values.size)];
        for (name, value) in all.into_iter().chain([(VERSION, 1)]) {
            let _ = SetPropW(window, name, Some(HANDLE(value as usize as *mut _)));
        }
    }
    tell();
}

/// It isn't in a stack any more.
pub fn withdraw(window: HWND) {
    for name in [VERSION, ORDER, CORNER, MONITOR, SIZE] {
        // SAFETY: a call about our own window, with a valid string
        let _ = unsafe { RemovePropW(window, name) };
    }
    tell();
}

fn tell() {
    let message = changed_message();
    for window in stacked_windows().into_iter().filter(|_| message != 0) {
        // SAFETY: at worst the window is gone, or belongs to somebody with more rights: then nothing happens
        let _ = unsafe { PostMessageW(Some(window), message, WPARAM(0), LPARAM(0)) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, top: i32, width: i32, height: i32) -> RECT {
        RECT { left, top, right: left + width, bottom: top + height }
    }

    fn screen(area: RECT, work: RECT, dpi: u32) -> Monitor {
        Monitor { id: String::new(), name: String::new(), area, work, dpi, is_main: true }
    }

    fn stack(corner: Corner, orders: &[u64], size: (i32, i32)) -> Stack {
        let monitor = screen(rect(0, 0, 1920, 1080), rect(0, 0, 1920, 1032), 96);
        let mut stack = Stack::empty(corner, &monitor);
        for (at, order) in orders.iter().enumerate() {
            stack.add(at as u64 + 1, Values::new(*order, corner, &monitor, size));
        }
        stack.others.sort_unstable();
        stack
    }

    /// The cases both apps have to agree about (docs/popup-stack.md).
    #[test]
    fn places() {
        use Corner::*;
        const SMALL: (i32, i32) = (480, 270);
        const LARGE: (i32, i32) = (640, 360);
        let check = |work: RECT, corner, gap, sizes: &[(i32, i32)], wanted: &[(i32, i32)]| {
            let places = stack_rects(&work, corner, sizes, gap);
            let wanted = wanted.iter().zip(sizes).map(|(at, size)| rect(at.0, at.1, size.0, size.1));
            let wanted: Vec<_> = wanted.collect();
            assert_eq!(places, wanted);
        };
        let work = rect(0, 0, 1920, 1032);
        check(work, BottomRight, 12, &[SMALL, LARGE], &[(1428, 750), (1268, 378)]);
        check(work, TopLeft, 12, &[LARGE, SMALL, SMALL], &[(12, 12), (12, 384), (12, 666)]);
        let four = [LARGE, SMALL, SMALL, SMALL];
        check(work, BottomRight, 12, &four, &[(1268, 660), (1428, 378), (1428, 96), (776, 750)]);
        let upright = [(293, 640), SMALL, SMALL];
        check(work, TopRight, 12, &upright, &[(1615, 12), (1428, 664), (936, 12)]);
        let scaled = [(720, 405), (960, 540), (720, 405)];
        let places = [(-2542, 969), (-2542, 411), (-1564, 969)];
        check(rect(-2560, 0, 2560, 1392), BottomLeft, 18, &scaled, &places);
        let places = [(508, 318), (508, 36), (16, 318), (16, 36), (508, 318)];
        check(rect(0, 0, 1000, 600), BottomRight, 12, &[SMALL; 5], &places);
        // nothing impossible comes out of impossible sizes
        for place in stack_rects(&work, BottomRight, &[(i32::MAX, i32::MAX), (0, -5), (1, 1)], 12) {
            assert!(place.left >= 12 && place.top >= 12 && place.right <= 1908 && place.bottom <= 1020);
        }
        assert_eq!(stack_rects(&RECT::default(), TopLeft, &[SMALL], 12).len(), 1);
    }

    #[test]
    fn values() {
        let monitor = |left, top| screen(rect(left, top, 1920, 1080), RECT::default(), 96);
        assert_eq!(monitor_value(&monitor(0, 0)), 0x8000_0000_8000_0000);
        assert_eq!(monitor_value(&monitor(-2560, 0)), 0x7FFF_F600_8000_0000);
        let values = Values::new(5, Corner::BottomRight, &monitor(0, 0), (480, 270));
        assert_eq!((values.corner, values.size, values.size()), (4, 480 << 32 | 270, (480, 270)));
        let mut stack = Stack::empty(Corner::BottomRight, &monitor(0, 0));
        // something is missing, or it's another stack
        for odd in [
            Values { order: 0, ..values },
            Values { corner: 0, ..values },
            Values { corner: 3, ..values },
            Values { monitor: 0, ..values },
            Values { monitor: monitor_value(&monitor(1920, 0)), ..values },
            Values { size: 480 << 32, ..values },
            Values { size: 270, ..values },
        ] {
            stack.add(1, odd);
        }
        assert!(stack.others.is_empty());
        stack.add(1, values);
        stack.add(2, Values { size: u64::MAX, ..values });
        assert_eq!(stack.others.len(), 2);
        assert_eq!(stack.others[1].size, (i32::MAX, i32::MAX));
    }

    #[test]
    fn orders() {
        let of = |orders: &[u64]| stack(Corner::BottomRight, orders, (480, 270));
        assert_eq!(of(&[]).end_at(1000), 1000 * STEP);
        assert_eq!(of(&[900 * STEP, 400 * STEP]).end_at(1000), 1000 * STEP);
        assert_eq!(of(&[1000 * STEP]).end_at(1000), 1001 * STEP);
        assert_eq!(of(&[]).end_at(0), 1);
        assert_eq!(of(&[u64::MAX]).end_at(1), u64::MAX);
        let three = of(&[10 * STEP, 20 * STEP, 30 * STEP]);
        assert_eq!(three.order_at(0, None), 9 * STEP);
        assert_eq!(three.order_at(1, None), 15 * STEP);
        // where it was
        assert_eq!(three.order_at(1, Some(11 * STEP)), 11 * STEP);
        assert_eq!(three.order_at(2, Some(11 * STEP)), 25 * STEP);
        assert_eq!(three.order_at(3, Some(99 * STEP)), 99 * STEP);
        assert!(three.order_at(3, None) >= 31 * STEP);
        // no number is left: the next place with one
        assert_eq!(of(&[7, 8, 20]).order_at(1, None), 14);
        assert_eq!(of(&[7, 8, 20]).order_at(0, None), 14);
        assert!(of(&[7, 8]).order_at(1, None) > 8);
    }

    #[test]
    fn dropping() {
        let own = HWND(std::ptr::without_provenance_mut(99));
        let size = (480, 270);
        let two = stack(Corner::BottomRight, &[10 * STEP, 20 * STEP], size);
        // between the two, at the end, and its place from its order
        let (at, slot) = two.drop_slot(&rect(1400, 500, 640, 360), size).unwrap();
        assert_eq!((at, slot), (1, rect(1428, 468, 480, 270)));
        assert_eq!(two.place(own, 15 * STEP, size), slot);
        assert_eq!(two.drop_slot(&rect(1430, 150, 480, 270), size).unwrap().0, 2);
        // in reach, and not
        assert!(two.drop_slot(&rect(1428 - 480 - 48, 750, 480, 270), size).is_some());
        assert!(two.drop_slot(&rect(1428 - 480 - 49, 750, 480, 270), size).is_none());
        // the same order twice: the handle decides
        assert_eq!(two.place(own, 10 * STEP, size), rect(1428, 468, 480, 270));
        // nobody else is there
        let none = stack(Corner::TopLeft, &[], size);
        assert_eq!(none.drop_slot(&rect(0, 0, 480, 270), size), Some((0, rect(12, 12, 480, 270))));
    }
}
