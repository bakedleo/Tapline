//! The window of a video without a video, for tests of the popup stack (tools/popup-stack-check.ps1).
//!
//! Commands on standard input, one per line; each is answered with one line:
//!   show W H NAME   a picture of this size comes      hide   it ends
//!   corner N        1 to 4 as in the stack, 5: centre   size F   a part of the width of the screen
//!   picture W H     the same video goes on in another size
//!   taken 0|1       OBS has the picture              again    "Show window" of the tray icon
//!   closed          whether somebody has closed it    quit

use std::io::BufRead;
use std::sync::{Arc, Mutex};
use tapline_screen::place::{Corner, Look};
use tapline_screen::window::Window;

fn main() {
    let look = Arc::new(Mutex::new(Look::default()));
    let desk = Arc::new({
        let look = look.clone();
        move || look.lock().unwrap().clone()
    });
    let window = Window::open("Tapline test".into(), desk).unwrap();
    println!("{}", window.handle().0 as usize);
    for line in std::io::stdin().lock().lines().map_while(Result::ok) {
        let words: Vec<&str> = line.split_whitespace().collect();
        let number = |at: usize| words.get(at).and_then(|word| word.parse::<f64>().ok()).unwrap_or(0.);
        let answer = match words.first().copied().unwrap_or("") {
            "show" => {
                window.reopen(words.get(3).copied().unwrap_or("A phone"), 0);
                window.set_picture_size((number(1) as u32, number(2) as u32));
                "ok"
            }
            "picture" => {
                window.set_picture_size((number(1) as u32, number(2) as u32));
                "ok"
            }
            "hide" => {
                window.hide();
                "ok"
            }
            "corner" => {
                let corners = [Corner::TopLeft, Corner::TopRight, Corner::BottomLeft, Corner::BottomRight];
                let corner = corners.get((number(1) as usize).wrapping_sub(1));
                look.lock().unwrap().corner = corner.copied().unwrap_or(Corner::Centre);
                "ok"
            }
            "size" => {
                look.lock().unwrap().size = number(1);
                "ok"
            }
            "taken" => {
                window.set_taken(number(1) > 0.);
                "ok"
            }
            "again" => {
                window.remote().show();
                "ok"
            }
            "closed" if window.is_closed() => "yes",
            "closed" => "no",
            "quit" => break,
            _ => "?",
        };
        println!("{answer}");
    }
}
