//! Which layer of a peer's camera to ask for: the one its tile needs here
//! (see `camera::layer_for`), lowered while the connection loses packets
//! and raised again once it holds.

use std::sync::Mutex;

use super::camera::{layer_for, LAYER_COUNT};

/// Packets are counted over windows at least this long.
const WINDOW_US: u64 = 2_000_000;
/// A window lasts until it holds this many: fewer say nothing about the
/// connection, and a still picture sends few.
const MIN_PACKETS: u32 = 50;
/// Asked again above this share of a window's packets: one layer down.
const LOSSY: f64 = 0.05;
/// At most this share for `STEADY_US`: one layer back up.
const CLEAN: f64 = 0.01;
const STEADY_US: u64 = 10_000_000;

/// What we ask one peer's camera for.
pub struct LayerChoice {
    state: Mutex<State>,
}

struct State {
    /// Device pixels its picture is shown at; 0 until the window says.
    height: u32,
    /// The highest layer the connection allows.
    cap: u8,
    window_start_us: u64,
    received: u32,
    missed: u32,
    steady_since_us: u64,
}

impl LayerChoice {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State {
                height: 0,
                cap: LAYER_COUNT - 1,
                window_start_us: 0,
                received: 0,
                missed: 0,
                steady_since_us: 0,
            }),
        }
    }

    /// The layer to ask of a peer that sends `offered` layers.
    pub fn layer(&self, offered: u8) -> u8 {
        let state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        state.asked(offered)
    }

    /// Its picture is now shown `height` device pixels tall. Returns
    /// whether the layer it needs changed.
    pub fn shown_at(&self, height: u32) -> bool {
        let mut state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let before = state.wanted();
        state.height = height;
        state.wanted() != before
    }

    /// A packet of its camera was asked for again.
    pub fn missed(&self) {
        let mut state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        state.missed = state.missed.saturating_add(1);
    }

    /// A packet of its camera, which sends `offered` layers, arrived at
    /// `now_us`. Returns whether the connection moved the layer we ask for.
    pub fn received(&self, now_us: u64, offered: u8) -> bool {
        let mut state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        state.received = state.received.saturating_add(1);
        if state.window_start_us == 0 {
            state.window_start_us = now_us;
            state.steady_since_us = now_us;
        }
        if now_us.saturating_sub(state.window_start_us) < WINDOW_US || state.received.saturating_add(state.missed) < MIN_PACKETS {
            return false;
        }
        let before = state.asked(offered);
        state.judge(now_us, before);
        state.window_start_us = now_us;
        state.received = 0;
        state.missed = 0;
        state.asked(offered) != before
    }
}

impl State {
    fn wanted(&self) -> u8 {
        layer_for(self.height).min(self.cap)
    }

    fn asked(&self, offered: u8) -> u8 {
        self.wanted().min(offered.saturating_sub(1))
    }

    /// Move the cap by the window that just ended, received at `layer`.
    fn judge(&mut self, now_us: u64, layer: u8) {
        let total = self.received.saturating_add(self.missed);
        let loss = f64::from(self.missed) / f64::from(total);
        if loss > LOSSY {
            self.cap = layer.saturating_sub(1);
            self.steady_since_us = now_us;
        } else if loss > CLEAN {
            self.steady_since_us = now_us;
        } else if self.cap < LAYER_COUNT - 1 && now_us.saturating_sub(self.steady_since_us) >= STEADY_US {
            self.cap += 1;
            self.steady_since_us = now_us;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One window of `received` packets with `missed` asked again, ending at `end_us`.
    fn window(choice: &LayerChoice, start_us: u64, received: u32, missed: u32) -> bool {
        window_of(choice, LAYER_COUNT, start_us, received, missed)
    }

    /// The same from a camera that sends `offered` layers.
    fn window_of(choice: &LayerChoice, offered: u8, start_us: u64, received: u32, missed: u32) -> bool {
        for _ in 0..missed {
            choice.missed();
        }
        let mut moved = false;
        for i in 0..received {
            moved |= choice.received(start_us + u64::from(i) * WINDOW_US / u64::from(received), offered);
        }
        moved | choice.received(start_us + WINDOW_US, offered)
    }

    #[test]
    fn tile_size_picks_layer() {
        let choice = LayerChoice::new();
        assert!(!choice.shown_at(300), "a small tile still takes the first layer");
        assert_eq!(choice.layer(3), 0);
        assert!(choice.shown_at(700));
        assert_eq!(choice.layer(3), 1);
        assert!(choice.shown_at(1080));
        assert_eq!(choice.layer(3), 2);
        assert_eq!(choice.layer(2), 1, "a 720p camera has no third layer");
        assert_eq!(choice.layer(0), 0, "a peer before layers sends the first");
    }

    #[test]
    fn loss_lowers_then_recovers() {
        let choice = LayerChoice::new();
        choice.shown_at(1080);
        choice.received(1, LAYER_COUNT);
        assert!(window(&choice, 1, 200, 20), "10% asked again lowers it");
        assert_eq!(choice.layer(3), 1);
        let mut at = 1 + WINDOW_US;
        // Clean windows: up again only after STEADY_US.
        let mut raised_after = None;
        for n in 1u32..=8 {
            if window(&choice, at, 200, 0) {
                raised_after = Some(n);
                break;
            }
            at += WINDOW_US;
        }
        assert_eq!(raised_after.map(|n| u64::from(n) * WINDOW_US >= STEADY_US), Some(true));
        assert_eq!(choice.layer(3), 2);
    }

    #[test]
    fn sparse_window_keeps_layer() {
        let choice = LayerChoice::new();
        choice.shown_at(1080);
        choice.received(1, LAYER_COUNT);
        assert!(!window(&choice, 1, 10, 10), "too few packets to judge");
        assert_eq!(choice.layer(3), 2);
    }

    /// A still picture sends 30 packets in a window: the window grows
    /// until it can judge, so the layer still comes back.
    #[test]
    fn sparse_stream_recovers() {
        let choice = LayerChoice::new();
        choice.shown_at(1080);
        choice.received(1, LAYER_COUNT);
        assert!(window(&choice, 1, 200, 20));
        assert_eq!(choice.layer(3), 1);
        let mut at = 1 + WINDOW_US;
        for _ in 0..20 {
            window(&choice, at, 30, 0);
            at += WINDOW_US;
        }
        assert_eq!(choice.layer(3), 2);
    }

    /// A 720p camera shown full screen: one lossy window already takes it
    /// below the layer it sends.
    #[test]
    fn loss_lowers_smaller_camera() {
        let choice = LayerChoice::new();
        choice.shown_at(1080);
        assert_eq!(choice.layer(2), 1);
        choice.received(1, 2);
        assert!(window_of(&choice, 2, 1, 200, 20));
        assert_eq!(choice.layer(2), 0);
    }
}
