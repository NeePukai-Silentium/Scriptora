//! The pressed wheel, as browsers have it: the text goes the way the mouse is from the place of the press, the faster
//! the farther. Held and moved, it goes until the wheel is let go; clicked, until the next click, key or turn of the
//! wheel. While it lasts the window shows a sign at the place of the press.

use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_MBUTTON};

use crate::carry::cursor;

/// So near the place of the press nothing moves, logical pixels.
const REST: f32 = 12.0;

pub struct Reader {
    from: (i32, i32),
    /// The wheel hasn't been let go since.
    held: bool,
    /// The mouse has been away from the place of the press.
    left: bool,
    /// What is less than a pixel waits for the next step.
    rest: (f32, f32),
}

/// Pixels a second: slow by the sign, several screens a second at the edge of the monitor.
fn speed(distance: f32) -> f32 {
    if distance.abs() < REST { 0.0 } else { distance.signum() * 0.012 * distance.abs().powf(2.2) }
}

impl Reader {
    pub fn start() -> Self {
        Self { from: cursor(), held: true, left: false, rest: (0.0, 0.0) }
    }

    /// How far the text goes now, to the right and down, whole physical pixels; `None`: it is over.
    pub fn step(&mut self, seconds: f32, scale: f32) -> Option<(f32, f32)> {
        let (x, y) = cursor();
        let away = ((x - self.from.0) as f32 / scale, (y - self.from.1) as f32 / scale);
        self.left |= away.0.abs() >= REST || away.1.abs() >= REST;
        // SAFETY: a plain question about a button.
        if self.held && unsafe { GetAsyncKeyState(VK_MBUTTON.0.into()) } >= 0 {
            self.held = false;
            if self.left {
                return None;
            }
        }
        let whole = |rest: &mut f32, distance: f32| {
            *rest += speed(distance) * scale * seconds;
            let step = rest.trunc();
            *rest -= step;
            step
        };
        Some((whole(&mut self.rest.0, away.0), whole(&mut self.rest.1, away.1)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_farther_the_faster() {
        assert_eq!(speed(11.0), 0.0);
        assert!(speed(30.0) > 10.0 && speed(30.0) < 40.0);
        assert!(speed(-300.0) < -3000.0);
    }
}
