//! Which layer of a peer's camera to ask for: the one its tile needs here
//! (see `camera::layer_for`), lowered while the layer that arrives loses
//! packets and raised again once it holds. A raise the connection can't carry
//! waits twice as long before the next try.

use std::sync::Mutex;

use super::camera::{layer_for, LAYER_COUNT};

/// Packets are counted over windows at least this long.
const WINDOW_US: u64 = 2_000_000;
/// A window lasts until it holds this many: fewer say nothing about the
/// connection, and a still picture sends few.
const MIN_PACKETS: u32 = 50;
/// Asked again above this share of a window's packets: one layer down.
const LOSSY: f64 = 0.05;
/// At most this share for the steady time: one layer back up. Some links
/// lose a packet or two in a hundred at any rate, and resends cover those.
const CLEAN: f64 = 0.02;
/// The steady time before a raise, doubled by each failed one up to
/// `STEADY_MOST_US`.
const STEADY_US: u64 = 10_000_000;
const STEADY_MOST_US: u64 = 160_000_000;
/// A raised layer received this long proved itself: the steady time resets.
const PROVEN_US: u64 = 60_000_000;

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
    /// The layer the current window counts; losses belong to what arrives.
    window_layer: Option<u8>,
    /// When the last packet came: a camera paused longer than a window
    /// starts a new one.
    last_packet_us: u64,
    received: u32,
    missed: u32,
    steady_since_us: u64,
    /// The steady time the next raise waits for.
    steady_us: u64,
    /// Whether the cap went up and has not proved itself yet.
    raised: bool,
    /// Time received at the raised cap since.
    proven_us: u64,
}

impl LayerChoice {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State {
                height: 0,
                cap: LAYER_COUNT - 1,
                window_start_us: 0,
                window_layer: None,
                last_packet_us: 0,
                received: 0,
                missed: 0,
                steady_since_us: 0,
                steady_us: STEADY_US,
                raised: false,
                proven_us: 0,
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

    /// A packet of `layer` of its camera, which sends `offered` layers,
    /// arrived at `now_us`. Returns whether the connection moved the layer
    /// we ask for.
    pub fn received(&self, now_us: u64, offered: u8, layer: u8) -> bool {
        let mut state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.window_layer.is_none() {
            state.steady_since_us = now_us;
        }
        let paused = now_us.saturating_sub(state.last_packet_us) > WINDOW_US;
        state.last_packet_us = now_us;
        if paused && state.window_layer.is_some() {
            state.steady_since_us = now_us;
        }
        if state.window_layer != Some(layer) || paused {
            state.window_layer = Some(layer);
            state.window_start_us = now_us;
            state.received = 0;
            state.missed = 0;
        }
        state.received = state.received.saturating_add(1);
        if now_us.saturating_sub(state.window_start_us) < WINDOW_US || state.received.saturating_add(state.missed) < MIN_PACKETS {
            return false;
        }
        let before = state.asked(offered);
        state.judge(now_us, layer, offered);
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

    /// Move the cap by the window of `layer` (of the `offered`) that just
    /// ended at `now_us`.
    fn judge(&mut self, now_us: u64, layer: u8, offered: u8) {
        let total = self.received.saturating_add(self.missed);
        let loss = f64::from(self.missed) / f64::from(total);
        if self.raised && layer == self.cap && loss <= LOSSY {
            self.proven_us = self.proven_us.saturating_add(now_us.saturating_sub(self.window_start_us));
            if self.proven_us >= PROVEN_US {
                self.steady_us = STEADY_US;
                self.raised = false;
            }
        }
        if loss > LOSSY {
            // The first layer has none below: its losses can't cap a larger
            // tile's layer later.
            if layer > 0 {
                if self.raised && layer == self.cap {
                    self.steady_us = (self.steady_us * 2).min(STEADY_MOST_US);
                }
                self.cap = layer - 1;
                self.raised = false;
            }
            self.steady_since_us = now_us;
        } else if loss > CLEAN {
            self.steady_since_us = now_us;
        } else if self.cap < layer_for(self.height).min(offered.saturating_sub(1)) && now_us.saturating_sub(self.steady_since_us) >= self.steady_us {
            self.cap += 1;
            self.raised = true;
            self.proven_us = 0;
            self.steady_since_us = now_us;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One window of `received` packets with `missed` asked again, from `start_us`.
    fn window(choice: &LayerChoice, start_us: u64, received: u32, missed: u32) -> bool {
        window_of(choice, LAYER_COUNT, start_us, received, missed)
    }

    /// The same from a camera that sends `offered` layers, each packet of
    /// the layer asked for then.
    fn window_of(choice: &LayerChoice, offered: u8, start_us: u64, received: u32, missed: u32) -> bool {
        let mut moved = false;
        for i in 0..received {
            moved |= choice.received(start_us + u64::from(i) * WINDOW_US / u64::from(received), offered, choice.layer(offered));
            // Asked again once the window counts its layer.
            if i == 0 {
                for _ in 0..missed {
                    choice.missed();
                }
            }
        }
        moved | choice.received(start_us + WINDOW_US, offered, choice.layer(offered))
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
        choice.received(1, LAYER_COUNT, choice.layer(LAYER_COUNT));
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
        choice.received(1, LAYER_COUNT, choice.layer(LAYER_COUNT));
        assert!(!window(&choice, 1, 10, 10), "too few packets to judge");
        assert_eq!(choice.layer(3), 2);
    }

    /// A still picture sends 30 packets in a window: the window grows
    /// until it can judge, so the layer still comes back.
    #[test]
    fn sparse_stream_recovers() {
        let choice = LayerChoice::new();
        choice.shown_at(1080);
        choice.received(1, LAYER_COUNT, choice.layer(LAYER_COUNT));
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
        choice.received(1, 2, 1);
        assert!(window_of(&choice, 2, 1, 200, 20));
        assert_eq!(choice.layer(2), 0);
    }

    /// Windows from `at` until the layer moves, at most `most`; how many it took.
    fn windows_until_moved(choice: &LayerChoice, at: &mut u64, missed: u32, most: u32) -> Option<u32> {
        for n in 1..=most {
            let moved = window(choice, *at, 200, missed);
            *at += WINDOW_US;
            if moved {
                return Some(n);
            }
        }
        None
    }

    /// Guards: regression: losses while a small tile took the first layer
    /// kept the full screen at it.
    #[test]
    fn first_layer_loss_spares_larger() {
        let choice = LayerChoice::new();
        choice.shown_at(300);
        choice.received(1, LAYER_COUNT, choice.layer(LAYER_COUNT));
        window(&choice, 1, 200, 40);
        assert!(choice.shown_at(1440));
        assert_eq!(choice.layer(3), 2);
    }

    /// A link that loses 1.5% at any rate still climbs back.
    #[test]
    fn light_loss_still_raises() {
        let choice = LayerChoice::new();
        choice.shown_at(1080);
        choice.received(1, LAYER_COUNT, choice.layer(LAYER_COUNT));
        window(&choice, 1, 200, 20);
        assert_eq!(choice.layer(3), 1);
        let mut at = 1 + WINDOW_US;
        assert!(windows_until_moved(&choice, &mut at, 3, 8).is_some());
        assert_eq!(choice.layer(3), 2);
    }

    #[test]
    fn failed_raise_waits_longer() {
        let choice = LayerChoice::new();
        choice.shown_at(1080);
        choice.received(1, LAYER_COUNT, choice.layer(LAYER_COUNT));
        window(&choice, 1, 200, 20);
        let mut at = 1 + WINDOW_US;
        let first = windows_until_moved(&choice, &mut at, 0, 20).expect("raised");
        assert!(windows_until_moved(&choice, &mut at, 20, 1).is_some(), "the raise fails");
        assert_eq!(choice.layer(3), 1);
        let second = windows_until_moved(&choice, &mut at, 0, 40).expect("raised again");
        assert!(second >= first * 2, "{second} windows after {first}");
    }

    /// Guards: regression: losses on the small tile's layer, counted when
    /// it went full screen, capped the full screen's layer.
    #[test]
    fn resize_starts_a_new_count() {
        let choice = LayerChoice::new();
        choice.shown_at(300);
        choice.received(1, LAYER_COUNT, choice.layer(LAYER_COUNT));
        for _ in 0..30 {
            choice.missed();
        }
        for i in 0..150 {
            choice.received(2 + i * 1000, LAYER_COUNT, 0);
        }
        assert!(choice.shown_at(1440));
        window(&choice, WINDOW_US / 2, 200, 0);
        assert_eq!(choice.layer(3), 2);
    }

    /// Time on a smaller tile does not prove a raised layer.
    #[test]
    fn small_tile_proves_nothing() {
        let choice = LayerChoice::new();
        choice.shown_at(1080);
        choice.received(1, LAYER_COUNT, choice.layer(LAYER_COUNT));
        window(&choice, 1, 200, 20);
        let mut at = 1 + WINDOW_US;
        let first = windows_until_moved(&choice, &mut at, 0, 20).expect("raised");
        choice.shown_at(300);
        for _ in 0..40 {
            window(&choice, at, 200, 0);
            at += WINDOW_US;
        }
        choice.shown_at(1080);
        assert!(windows_until_moved(&choice, &mut at, 20, 1).is_some(), "the raise fails");
        let second = windows_until_moved(&choice, &mut at, 0, 40).expect("raised again");
        assert!(second >= first * 2, "{second} windows after {first}");
    }

    /// Guards: regression: a peer's camera, once it offers more layers,
    /// was judged by the losses of the one it sent before.
    #[test]
    fn more_layers_start_clean() {
        let choice = LayerChoice::new();
        choice.shown_at(1080);
        window_of(&choice, 1, 1, 200, 40);
        assert_eq!(choice.layer(3), 2, "the first layer's losses cap nothing");
        window(&choice, 1 + WINDOW_US, 200, 0);
        assert_eq!(choice.layer(3), 2);
    }

    /// A camera paused for a minute proves nothing about the layer it
    /// comes back on.
    #[test]
    fn pause_proves_nothing() {
        let choice = LayerChoice::new();
        choice.shown_at(1080);
        choice.received(1, LAYER_COUNT, choice.layer(LAYER_COUNT));
        window(&choice, 1, 200, 20);
        let mut at = 1 + WINDOW_US;
        let first = windows_until_moved(&choice, &mut at, 0, 20).expect("raised");
        choice.received(at, LAYER_COUNT, choice.layer(LAYER_COUNT));
        at += PROVEN_US + WINDOW_US;
        assert!(windows_until_moved(&choice, &mut at, 20, 1).is_some(), "the raise fails");
        let second = windows_until_moved(&choice, &mut at, 0, 40).expect("raised again");
        assert!(second >= first * 2, "{second} windows after {first}");
    }
}
