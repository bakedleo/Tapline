//! A stand-in for Porchlight in the shared popup stack (docs/popup-stack.md), for tests. It comes from there
//! (examples/popup_stack_peer.rs, MIT License, Copyright (c) 2026 Porchlight contributors), was written from
//! the description alone, and uses none of our code: a mistake there or here shows as a disagreement.
//! tools/popup-stack-check.ps1 drives it.
//!
//! Commands on standard input, one per line; each is answered with one line:
//!   open W H       a new window with this normal size        close N        closes window N
//!   size N W H     as if the user had resized it             full N         full screen on or off
//!   out N X Y      dragged out of the stack, to X Y          drop N X Y     dropped there
//!   back N         "Back to stack"                           corner C       1 to 4, see the spec
//!   stats          messages received and posted, windows moved                quit
//! The windows can also be dragged with the mouse.

#![allow(unsafe_op_in_unsafe_fn, clippy::manual_dangling_ptr)]

#[cfg(not(windows))]
fn main() {}

#[cfg(windows)]
fn main() {
    peer::run();
}

#[cfg(windows)]
mod peer {
    use std::cell::RefCell;
    use std::io::{BufRead, Write};
    use windows::Win32::Foundation::*;
    use windows::Win32::Graphics::Gdi::*;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::SystemInformation::GetTickCount64;
    use windows::Win32::UI::HiDpi::*;
    use windows::Win32::UI::WindowsAndMessaging::*;
    use windows_core::{BOOL, PCWSTR, w};

    type Area = (i32, i32, i32, i32); // x, y, width, height
    const NAMES: [PCWSTR; 5] = [
        w!("PopupStack.Version"),
        w!("PopupStack.Order"),
        w!("PopupStack.Corner"),
        w!("PopupStack.Monitor"),
        w!("PopupStack.Size"),
    ];
    const ORDER_STEP: u64 = 1 << 20;
    const WM_COMMAND_LINE: u32 = WM_APP + 1;

    #[derive(Clone)]
    struct Win {
        n: u32,
        h: isize,
        order: u64,
        size: (i32, i32),
        stacked: bool,
        full: bool,
        dragging: bool,
        told: Option<[u64; 4]>,
    }

    #[derive(Default)]
    struct Peer {
        wins: Vec<Win>,
        next: u32,
        corner: u64,
        msg: u32,
        received: u64,
        posted: u64,
        moved: u64,
    }

    thread_local!(static PEER: RefCell<Peer> = RefCell::new(Peer { corner: 4, next: 1, ..Default::default() }));

    fn hwnd(h: isize) -> HWND {
        HWND(h as *mut _)
    }

    fn get(h: HWND, name: PCWSTR) -> u64 {
        unsafe { GetPropW(h, name).0 as u64 }
    }

    /// Work area, dpi and the published value of the primary monitor.
    fn monitor() -> (Area, i32, u64, Area) {
        unsafe {
            let m = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
            let mut mi =
                MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
            let _ = GetMonitorInfoW(m, &mut mi);
            let (mut dx, mut dy) = (96, 96);
            let _ = GetDpiForMonitor(m, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
            let area = |r: RECT| (r.left, r.top, r.right - r.left, r.bottom - r.top);
            let flip = |v: i32| (v as i64 + (1i64 << 31)) as u64;
            (
                area(mi.rcWork),
                dx as i32,
                flip(mi.rcMonitor.left) * (1 << 32) + flip(mi.rcMonitor.top),
                area(mi.rcMonitor),
            )
        }
    }

    fn visible_windows() -> Vec<HWND> {
        unsafe extern "system" fn cb(h: HWND, l: LPARAM) -> BOOL {
            if IsWindowVisible(h).as_bool() {
                (*(l.0 as *mut Vec<HWND>)).push(h);
            }
            TRUE
        }
        let mut v: Vec<HWND> = vec![];
        unsafe {
            let _ = EnumWindows(Some(cb), LPARAM(&mut v as *mut _ as isize));
        }
        v
    }

    fn layout(area: Area, corner: u64, gap: i32, sizes: &[(i32, i32)]) -> Vec<Area> {
        let (inner_w, inner_h) = (area.2 - 2 * gap, area.3 - 2 * gap);
        let mut along = 0; // how far the column is from the corner
        let mut widest = 0;
        let mut used = 0; // height used in the column, with the gaps
        sizes
            .iter()
            .map(|&(w, h)| {
                let (w, h) = (w.min(inner_w), h.min(inner_h));
                if used != 0 && used + h > inner_h {
                    along += widest + gap;
                    widest = 0;
                    used = 0;
                }
                if along + w > inner_w {
                    along = 0;
                }
                let (from_side, from_edge) = (gap + along, gap + used);
                used += h + gap;
                widest = widest.max(w);
                let x = if corner % 2 == 1 { area.0 + from_side } else { area.0 + area.2 - from_side - w };
                let y = if corner <= 2 { area.1 + from_edge } else { area.1 + area.3 - from_edge - h };
                (x, y, w, h)
            })
            .collect()
    }

    fn limited(size: (i32, i32), area: Area, gap: i32) -> (i32, i32) {
        let f = ((area.2 - 2 * gap) as f64 / size.0 as f64)
            .min((area.3 - 2 * gap) as f64 / size.1 as f64)
            .min(1.0);
        ((size.0 as f64 * f) as i32, (size.1 as f64 * f) as i32)
    }

    impl Peer {
        fn win(&mut self, n: u32) -> Option<&mut Win> {
            self.wins.iter_mut().find(|w| w.n == n)
        }

        /// Everything in this stack: order, handle, size.
        fn stack(&self, without: isize) -> Vec<(u64, u64, (i32, i32))> {
            let (_, _, mon, _) = monitor();
            let mut v: Vec<_> = visible_windows()
                .into_iter()
                .filter(|h| h.0 as isize != without)
                .filter_map(|h| {
                    let p = NAMES.map(|n| get(h, n));
                    let size = ((p[4] >> 32) as i32, p[4] as u32 as i32);
                    (p.iter().all(|&x| x != 0)
                        && p[2] == self.corner
                        && p[3] == mon
                        && size.0 != 0
                        && size.1 != 0)
                        .then_some((p[1], h.0 as u64, size))
                })
                .collect();
            v.sort();
            v
        }

        fn end_order(&self, h: isize) -> u64 {
            let top = self.stack(h).last().map(|m| m.0 + ORDER_STEP).unwrap_or(0);
            top.max(unsafe { GetTickCount64() } << 20)
        }

        fn tell(&mut self) {
            for h in visible_windows() {
                if get(h, NAMES[0]) != 0 {
                    unsafe {
                        let _ = PostMessageW(Some(h), self.msg, WPARAM(0), LPARAM(0));
                    }
                    self.posted += 1;
                }
            }
        }

        fn publish(&mut self) {
            let (area, dpi, mon, _) = monitor();
            let corner = self.corner;
            let mut changed = false;
            for w in self.wins.iter_mut().filter(|w| w.stacked) {
                let (sw, sh) = limited(w.size, area, 12 * dpi / 96);
                let now = [w.order, corner, mon, ((sw as u64) << 32) + sh as u64];
                if w.told != Some(now) {
                    unsafe {
                        let _ = RemovePropW(hwnd(w.h), NAMES[0]);
                        for (n, v) in NAMES[1..].iter().zip(now) {
                            let _ = SetPropW(hwnd(w.h), *n, Some(HANDLE(v as *mut _)));
                        }
                        let _ = SetPropW(hwnd(w.h), NAMES[0], Some(HANDLE(1 as *mut _)));
                    }
                    w.told = Some(now);
                    changed = true;
                }
            }
            if changed {
                self.tell();
            }
        }

        fn leave(&mut self, n: u32) {
            let Some(w) = self.win(n) else { return };
            w.stacked = false;
            if w.told.take().is_some() {
                let h = hwnd(w.h);
                for p in NAMES {
                    unsafe {
                        let _ = RemovePropW(h, p);
                    }
                }
                self.tell();
            }
        }

        fn arrange(&mut self) {
            self.publish();
            let (area, dpi, _, _) = monitor();
            let all = self.stack(0);
            let sizes: Vec<_> = all.iter().map(|m| m.2).collect();
            for (m, r) in all.iter().zip(layout(area, self.corner, 12 * dpi / 96, &sizes)) {
                let Some(w) = self.wins.iter().find(|w| w.h as u64 == m.1 && !w.full && !w.dragging) else {
                    continue;
                };
                if rect(w.h) != r {
                    self.moved += 1;
                    place(w.h, r);
                }
            }
        }

        fn drop_at(&mut self, n: u32) {
            let Some(w) = self.win(n) else { return };
            w.dragging = false;
            let (h, size) = (w.h, w.size);
            let (area, dpi, _, _) = monitor();
            let others = self.stack(h);
            let r = rect(h);
            let centre = |a: Area| (2 * a.0 as i64 + a.2 as i64, 2 * a.1 as i64 + a.3 as i64);
            let (cx, cy) = centre(r);
            let best = (0..=others.len())
                .map(|i| {
                    let mut s: Vec<_> = others.iter().map(|m| m.2).collect();
                    s.insert(i, size);
                    let slot = layout(area, self.corner, 12 * dpi / 96, &s)[i];
                    let (x, y) = centre(slot);
                    ((x - cx).pow(2) + (y - cy).pow(2), i, slot)
                })
                .min_by_key(|b| (b.0, b.1))
                .unwrap();
            let away = |a: i32, aw: i32, b: i32, bw: i32| (b - a - aw).max(a - b - bw).max(0) as f64;
            let slot = best.2;
            let near = away(slot.0, slot.2, r.0, r.2).hypot(away(slot.1, slot.3, r.1, r.3)).round() as i32
                <= 48 * dpi / 96;
            if !near {
                self.leave(n);
            } else {
                let end = self.end_order(h);
                let order = (best.1..others.len())
                    .find_map(|i| {
                        let hi = others[i].0;
                        if i == 0 {
                            return (hi > ORDER_STEP).then(|| hi - ORDER_STEP);
                        }
                        let lo = others[i - 1].0;
                        (hi - lo > 1).then(|| lo + (hi - lo) / 2)
                    })
                    .unwrap_or(end);
                let w = self.win(n).unwrap();
                w.order = order;
                w.stacked = true;
            }
            self.arrange();
        }

        fn command(&mut self, line: &str) -> String {
            let mut it = line.split_whitespace();
            let what = it.next().unwrap_or("");
            let a: Vec<i32> = it.filter_map(|x| x.parse().ok()).collect();
            let arg = |i: usize| a.get(i).copied().unwrap_or(0);
            let n = arg(0) as u32;
            match what {
                "open" => {
                    let size = (arg(0), arg(1));
                    let (area, dpi, _, _) = monitor();
                    let order = self.end_order(0);
                    let mut sizes: Vec<_> = self.stack(0).iter().map(|m| m.2).collect();
                    sizes.push(limited(size, area, 12 * dpi / 96));
                    let r = *layout(area, self.corner, 12 * dpi / 96, &sizes).last().unwrap();
                    let id = self.next;
                    self.next += 1;
                    let h = unsafe {
                        let title: Vec<u16> = format!("Peer {id}\0").encode_utf16().collect();
                        let ex = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
                        let inst = GetModuleHandleW(None).unwrap();
                        let h = CreateWindowExW(
                            ex,
                            w!("PopupStackPeer"),
                            PCWSTR(title.as_ptr()),
                            WS_POPUP,
                            r.0,
                            r.1,
                            r.2,
                            r.3,
                            None,
                            None,
                            Some(inst.into()),
                            None,
                        )
                        .unwrap();
                        let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
                        h.0 as isize
                    };
                    self.wins.push(Win {
                        n: id,
                        h,
                        order,
                        size,
                        stacked: true,
                        full: false,
                        dragging: false,
                        told: None,
                    });
                    self.arrange();
                    return format!("{id} {h}");
                }
                "close" => {
                    self.leave(n);
                    if let Some(i) = self.wins.iter().position(|w| w.n == n) {
                        let w = self.wins.remove(i);
                        unsafe {
                            let _ = DestroyWindow(hwnd(w.h));
                        }
                    }
                }
                "size" => {
                    if let Some(w) = self.win(n) {
                        w.size = (arg(1), arg(2));
                    }
                }
                "full" => {
                    let full = monitor().3;
                    if let Some(w) = self.win(n) {
                        w.full = !w.full;
                        if w.full {
                            place(w.h, full);
                        }
                    }
                }
                "out" | "drop" => {
                    if let Some(w) = self.win(n) {
                        let r = rect(w.h);
                        place(w.h, (arg(1), arg(2), r.2, r.3));
                    }
                    if what == "out" {
                        self.leave(n);
                    } else {
                        self.drop_at(n);
                    }
                }
                "back" => {
                    let h = self.win(n).map(|w| w.h).unwrap_or(0);
                    let order = self.end_order(h);
                    if let Some(w) = self.win(n) {
                        w.order = order;
                        w.stacked = true;
                    }
                }
                "corner" => self.corner = arg(0) as u64,
                "stats" => return format!("{} {} {}", self.received, self.posted, self.moved),
                _ => return "?".into(),
            }
            self.arrange();
            "ok".into()
        }
    }

    fn rect(h: isize) -> Area {
        let mut r = RECT::default();
        unsafe {
            let _ = GetWindowRect(hwnd(h), &mut r);
        }
        (r.left, r.top, r.right - r.left, r.bottom - r.top)
    }

    fn place(h: isize, r: Area) {
        unsafe {
            let _ = SetWindowPos(hwnd(h), None, r.0, r.1, r.2, r.3, SWP_NOZORDER | SWP_NOACTIVATE);
        }
    }

    /// Runs `f`, unless this message came while the peer was already at work (then the
    /// two-second check catches up).
    fn with(f: impl FnOnce(&mut Peer)) {
        PEER.with(|p| {
            if let Ok(mut p) = p.try_borrow_mut() {
                f(&mut p)
            }
        });
    }

    unsafe extern "system" fn wndproc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        let me = h.0 as isize;
        match msg {
            WM_COMMAND_LINE => {
                let line = Box::from_raw(lp.0 as *mut String);
                if line.trim() == "quit" {
                    with(|p| {
                        for n in p.wins.iter().map(|w| w.n).collect::<Vec<_>>() {
                            p.command(&format!("close {n}"));
                        }
                    });
                    PostQuitMessage(0);
                    return LRESULT(0);
                }
                with(|p| {
                    println!("{}", p.command(&line));
                    let _ = std::io::stdout().flush();
                });
            }
            WM_TIMER => with(|p| {
                if p.wins.iter().any(|w| w.stacked) {
                    p.arrange();
                }
            }),
            WM_NCHITTEST => return LRESULT(HTCAPTION as isize),
            WM_ENTERSIZEMOVE => {
                with(|p| p.wins.iter_mut().filter(|w| w.h == me).for_each(|w| w.dragging = true))
            }
            WM_EXITSIZEMOVE => with(|p| {
                if let Some(n) = p.wins.iter().find(|w| w.h == me).map(|w| w.n) {
                    p.drop_at(n);
                }
            }),
            m if m >= 0xC000 && with_msg(m) => {}
            _ => return DefWindowProcW(h, msg, wp, lp),
        }
        LRESULT(0)
    }

    fn with_msg(m: u32) -> bool {
        let mut mine = false;
        with(|p| {
            mine = m == p.msg;
            if mine {
                p.received += 1;
                p.arrange();
            }
        });
        mine
    }

    pub fn run() {
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let inst = GetModuleHandleW(None).unwrap();
            let class = w!("PopupStackPeer");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: inst.into(),
                lpszClassName: class,
                hbrBackground: CreateSolidBrush(COLORREF(0x00a0_6020)),
                ..Default::default()
            };
            RegisterClassW(&wc);
            PEER.with(|p| p.borrow_mut().msg = RegisterWindowMessageW(w!("PopupStack.Changed")));
            // hidden: takes the commands and the timer
            let main = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                w!(""),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(inst.into()),
                None,
            )
            .unwrap();
            SetTimer(Some(main), 1, 2000, None);
            let to = main.0 as isize;
            std::thread::spawn(move || {
                let send = |s: String| {
                    let _ = PostMessageW(
                        Some(hwnd(to)),
                        WM_COMMAND_LINE,
                        WPARAM(0),
                        LPARAM(Box::into_raw(Box::new(s)) as isize),
                    );
                };
                for line in std::io::stdin().lock().lines().map_while(Result::ok) {
                    send(line);
                }
                send("quit".into()); // the driver is gone
            });
            let mut m = MSG::default();
            while GetMessageW(&mut m, None, 0, 0).as_bool() {
                DispatchMessageW(&m);
            }
        }
    }
}
