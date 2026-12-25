//! Whether somebody holds a window with the mouse. From the press on, not only when it moves: until it's let
//! go, nothing else may move it, else it slides away under the pointer. Without a window, for the tests.

use std::cell::Cell;

type Point = (i32, i32);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum State {
    #[default]
    Free,
    /// where on the screen; None: on something that doesn't move the window, as a button.
    /// (Not in the window: there the place also changes when the window moves under a pointer that rests.)
    Pressed(Option<Point>),
    /// Windows is asked to move it, and takes the mouse away from the window for that
    Starting,
    Dragged,
}

#[derive(Debug, Default)]
pub struct Hold(Cell<State>);

impl Hold {
    pub fn press(&self, at: Option<Point>) {
        self.0.set(State::Pressed(at));
    }

    /// The pointer is here now. True once, when it's so far away that somebody means to drag the window.
    pub fn is_pulled(&self, (x, y): Point, far: Point) -> bool {
        let State::Pressed(Some(from)) = self.0.get() else { return false };
        let is_far = (x - from.0).abs() > far.0 || (y - from.1).abs() > far.1;
        if is_far {
            self.0.set(State::Starting);
        }
        is_far
    }

    /// Windows moves it, or changes its size.
    pub fn grasp(&self) {
        self.0.set(State::Dragged);
    }

    /// Nothing but its holder may move it.
    pub fn is_held(&self) -> bool {
        self.0.get() != State::Free
    }

    pub fn is_dragged(&self) -> bool {
        self.0.get() == State::Dragged
    }

    /// True if it was held: it belongs to its place again.
    pub fn let_go(&self) -> bool {
        self.0.take() != State::Free
    }

    /// The mouse belongs to another window now, or this one is gone. True if that ends a press; a drag has an
    /// end of its own.
    pub fn end_press(&self) -> bool {
        matches!(self.0.get(), State::Pressed(_)) && self.let_go()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FAR: Point = (4, 4);

    #[test]
    fn a_press_holds() {
        let hold = Hold::default();
        assert!(!hold.is_held() && !hold.let_go() && !hold.is_pulled((500, 500), FAR));
        hold.press(Some((100, 100)));
        assert!(hold.is_held() && !hold.is_dragged());
        // (exactly as far as Windows allows for a click)
        assert!(!hold.is_pulled((104, 96), FAR) && hold.is_held());
        assert!(hold.let_go() && !hold.is_held() && !hold.let_go());
    }

    #[test]
    fn a_button_holds_but_never_drags() {
        let hold = Hold::default();
        hold.press(None);
        assert!(!hold.is_pulled((900, 900), FAR) && hold.is_held());
        assert!(hold.end_press() && !hold.is_held() && !hold.end_press());
    }

    #[test]
    fn a_drag_from_its_begin_to_its_end() {
        let hold = Hold::default();
        hold.press(Some((-300, 20)));
        assert!(hold.is_pulled((-305, 20), FAR));
        // only once; and giving the mouse to Windows is no end
        assert!(!hold.is_pulled((-400, 20), FAR) && !hold.end_press() && hold.is_held());
        hold.grasp();
        assert!(hold.is_dragged() && !hold.end_press() && hold.is_held());
        assert!(hold.let_go() && !hold.is_held() && !hold.is_dragged());
        // the edges: without a press that we see
        hold.grasp();
        assert!(hold.is_held() && hold.let_go());
    }

    /// Between our request and Windows' answer there is no gap, and it doesn't stay held without a drag.
    #[test]
    fn windows_does_not_begin_a_drag() {
        let hold = Hold::default();
        hold.press(Some((0, 0)));
        assert!(hold.is_pulled((0, 9), FAR));
        // the capture goes, the pointer moves on, the window may be hidden: Windows still has the word
        assert!(!hold.end_press() && !hold.is_pulled((0, 30), FAR) && hold.is_held() && !hold.is_dragged());
        // the button was up already, or Esc: the request comes back
        assert!(hold.let_go() && !hold.is_held() && !hold.let_go());
        // it did begin and end meanwhile: nothing is left to do after the request
        hold.press(Some((0, 0)));
        assert!(hold.is_pulled((9, 0), FAR));
        hold.grasp();
        assert!(hold.let_go() && !hold.let_go());
        // the next press is a new one
        hold.press(Some((50, 50)));
        assert!(!hold.is_pulled((52, 50), FAR) && hold.is_pulled((60, 50), FAR));
    }
}
