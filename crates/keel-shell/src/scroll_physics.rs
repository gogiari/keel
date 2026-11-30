#![allow(dead_code)] // Wired into keel-shell compositor loop in Wave 4.2.

use std::collections::HashMap;
use winit::event::{MouseScrollDelta, TouchPhase};

/// Logical CSS pixels per discrete mouse-wheel line notch.
pub const LINE_SCROLL_PX: f32 = 40.0;

/// Apple-style rubber-band resistance factor (`c = 0.55`).
const RUBBER_BAND_COEFF: f32 = 0.55;

/// Angular frequency (rad/s) for critically-damped overscroll snap-back spring.
const SNAP_BACK_OMEGA: f32 = 18.0;

/// Angular frequency (rad/s) for critically-damped line-wheel smooth scroll spring.
const LINE_SPRING_OMEGA: f32 = 22.0;

/// Exponential velocity decay rate (1/s) for free momentum scrolling.
const MOMENTUM_DECAY_RATE: f32 = 3.2;

/// Position threshold (CSS px) below which springs snap to exact rest.
const SETTLE_POS_EPS: f32 = 0.05;

/// Velocity threshold (CSS px/s) below which motion stops completely.
const SETTLE_VEL_EPS: f32 = 0.5;

/// Default minimum interval (ms) between coalesced scroll commits sent to the Engine thread.
pub const DEFAULT_COMMIT_INTERVAL_MS: f64 = 16.0;

/// Trackpad / touch gesture phase for scroll input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollPhase {
    Started,
    Moved,
    Ended,
    Cancelled,
}

impl From<TouchPhase> for ScrollPhase {
    fn from(phase: TouchPhase) -> Self {
        match phase {
            TouchPhase::Started => Self::Started,
            TouchPhase::Moved => Self::Moved,
            TouchPhase::Ended => Self::Ended,
            TouchPhase::Cancelled => Self::Cancelled,
        }
    }
}

/// Scroll input delta in scroll-offset sign convention (positive X scrolls right, positive Y scrolls down).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ScrollDelta {
    /// Direct logical CSS pixel delta `(dx, dy)` (trackpad / precision scroll).
    Pixel(f32, f32),
    /// Discrete wheel lines `(lx, ly)`; converted to `LINE_SCROLL_PX` (40.0 CSS px) per line.
    Line(f32, f32),
}

impl ScrollDelta {
    /// Converts a `winit::event::MouseScrollDelta` into scroll-offset `ScrollDelta`.
    ///
    /// `winit` reports positive deltas as scrolling content downward/rightward (moving viewport up/left),
    /// so this negates the vector and divides `PixelDelta` by `dpr` to yield logical CSS pixels.
    pub fn from_winit(delta: MouseScrollDelta, dpr: f32) -> Self {
        let scale = if dpr.is_finite() && dpr > 0.0 { dpr } else { 1.0 };
        match delta {
            MouseScrollDelta::LineDelta(x, y) => Self::Line(-x, -y),
            MouseScrollDelta::PixelDelta(pos) => {
                Self::Pixel(-(pos.x as f32) / scale, -(pos.y as f32) / scale)
            }
        }
    }
}

/// macOS-style asymptotic rubber-band resistance for overscroll past `[0, max_scroll]`.
///
/// Always strictly bounded by `(-dimension, dimension)` with initial slope `0.55` near `0`.
pub fn rubber_band_offset(overscroll: f32, dimension: f32) -> f32 {
    if overscroll == 0.0 || dimension <= 0.0 || !overscroll.is_finite() {
        return 0.0;
    }
    let sign = overscroll.signum();
    let d = overscroll.abs();
    let damped = (1.0 - 1.0 / ((d * RUBBER_BAND_COEFF / dimension) + 1.0)) * dimension;
    sign * damped
}

/// Inverse of [`rubber_band_offset`] used to seamlessly re-grab a layer mid-bounce without jumps.
fn inverse_rubber_band(visual_overscroll: f32, dimension: f32) -> f32 {
    if visual_overscroll == 0.0 || dimension <= 0.0 || !visual_overscroll.is_finite() {
        return 0.0;
    }
    let sign = visual_overscroll.signum();
    let y = visual_overscroll.abs().min(dimension * 0.99);
    let raw = ((1.0 / (1.0 - y / dimension)) - 1.0) * dimension / RUBBER_BAND_COEFF;
    sign * raw
}

/// Advances a 1D critically-damped harmonic spring analytically over `dt` seconds.
///
/// Exact closed-form solution of `x'' + 2*omega*x' + omega^2*(x - target) = 0`:
/// unconditionally stable and frame-rate independent across 60Hz, 120Hz, and 240Hz.
pub fn step_critically_damped_spring(
    pos: f32,
    vel: f32,
    target: f32,
    omega: f32,
    dt: f32,
) -> (f32, f32) {
    let x0 = pos - target;
    let exp = (-omega * dt).exp();
    let coeff = vel + omega * x0;
    let new_x = (x0 + coeff * dt) * exp;
    let new_v = (vel - coeff * omega * dt) * exp;
    (target + new_x, new_v)
}

#[derive(Debug, Clone)]
struct ScrollLayerState {
    offset: [f32; 2],
    raw_offset: [f32; 2],
    max_scroll: [f32; 2],
    viewport_size: [f32; 2],
    velocity: [f32; 2],
    smooth_target: [Option<f32>; 2],
    in_gesture: bool,
    snapping_back: [bool; 2],
    dirty_commit: bool,
    last_committed: [f32; 2],
}

impl Default for ScrollLayerState {
    fn default() -> Self {
        Self {
            offset: [0.0, 0.0],
            raw_offset: [0.0, 0.0],
            max_scroll: [0.0, 0.0],
            viewport_size: [800.0, 600.0],
            velocity: [0.0, 0.0],
            smooth_target: [None, None],
            in_gesture: false,
            snapping_back: [false, false],
            dirty_commit: false,
            last_committed: [0.0, 0.0],
        }
    }
}

impl ScrollLayerState {
    fn clamped_offset(&self) -> [f32; 2] {
        [
            self.offset[0].clamp(0.0, self.max_scroll[0]),
            self.offset[1].clamp(0.0, self.max_scroll[1]),
        ]
    }

    fn is_overscrolled_axis(&self, axis: usize) -> bool {
        self.offset[axis] < -SETTLE_POS_EPS
            || self.offset[axis] > self.max_scroll[axis] + SETTLE_POS_EPS
    }

    fn is_animating(&self) -> bool {
        for axis in 0..2 {
            if self.smooth_target[axis].is_some()
                || self.snapping_back[axis]
                || self.velocity[axis].abs() >= SETTLE_VEL_EPS
            {
                return true;
            }
            if !self.in_gesture && self.is_overscrolled_axis(axis) {
                return true;
            }
        }
        false
    }

    fn sync_raw_from_visual(&mut self) {
        for axis in 0..2 {
            let max = self.max_scroll[axis];
            let dim = self.viewport_size[axis].max(1.0);
            let cur = self.offset[axis];
            self.raw_offset[axis] = if cur < 0.0 {
                inverse_rubber_band(cur, dim)
            } else if cur > max {
                max + inverse_rubber_band(cur - max, dim)
            } else {
                cur
            };
        }
    }

    fn mark_dirty_if_clamped_changed(&mut self) {
        let clamped = self.clamped_offset();
        if (clamped[0] - self.last_committed[0]).abs() > 1e-3
            || (clamped[1] - self.last_committed[1]).abs() > 1e-3
        {
            self.dirty_commit = true;
        }
    }
}

/// High-refresh (120–240Hz) compositor scroll physics controller.
///
/// Drives rubber-band overscroll resistance, critically-damped snap-back and line-wheel springs,
/// momentum decay, and coalesced scroll commits back to the Engine thread.
#[derive(Debug, Default)]
pub struct ScrollController {
    layers: HashMap<usize, ScrollLayerState>,
    last_commit_ms: Option<f64>,
    commit_interval_ms: f64,
}

impl ScrollController {
    pub fn new() -> Self {
        Self {
            layers: HashMap::new(),
            last_commit_ms: None,
            commit_interval_ms: DEFAULT_COMMIT_INTERVAL_MS,
        }
    }

    /// Sets the minimum interval (ms) between throttled Engine scroll sync commits.
    pub fn set_commit_interval_ms(&mut self, interval_ms: f64) {
        self.commit_interval_ms = interval_ms.max(0.0);
    }

    /// Configures or updates scroll bounds and viewport size for a compositor layer.
    pub fn configure_layer(&mut self, layer_id: usize, max_scroll: [f32; 2], viewport_size: [f32; 2]) {
        let layer = self.layers.entry(layer_id).or_default();
        layer.max_scroll = [max_scroll[0].max(0.0), max_scroll[1].max(0.0)];
        layer.viewport_size = [viewport_size[0].max(1.0), viewport_size[1].max(1.0)];

        for axis in 0..2 {
            if let Some(target) = layer.smooth_target[axis] {
                layer.smooth_target[axis] = Some(target.clamp(0.0, layer.max_scroll[axis]));
            }
            if !layer.in_gesture && layer.is_overscrolled_axis(axis) {
                layer.snapping_back[axis] = true;
            }
        }
    }

    /// Sets a layer's scroll offset directly (e.g., from JS `scrollTo`), cancelling active animation.
    pub fn set_offset(&mut self, layer_id: usize, offset: [f32; 2]) {
        let layer = self.layers.entry(layer_id).or_default();
        let clamped = [
            offset[0].clamp(0.0, layer.max_scroll[0]),
            offset[1].clamp(0.0, layer.max_scroll[1]),
        ];
        layer.offset = clamped;
        layer.raw_offset = clamped;
        layer.velocity = [0.0, 0.0];
        layer.smooth_target = [None, None];
        layer.snapping_back = [false, false];
        layer.in_gesture = false;
        layer.last_committed = clamped;
        layer.dirty_commit = false;
    }

    /// Returns the current visual scroll offset (including any active rubber-band overscroll).
    pub fn offset(&self, layer_id: usize) -> [f32; 2] {
        self.layers
            .get(&layer_id)
            .map(|l| l.offset)
            .unwrap_or([0.0, 0.0])
    }

    /// Returns the current scroll velocity in CSS px/s for `layer_id`.
    pub fn velocity(&self, layer_id: usize) -> [f32; 2] {
        self.layers
            .get(&layer_id)
            .map(|l| l.velocity)
            .unwrap_or([0.0, 0.0])
    }

    /// Applies a trackpad pixel or discrete mouse-wheel line scroll event to `layer_id`.
    pub fn apply_scroll(&mut self, layer_id: usize, delta: ScrollDelta, phase: ScrollPhase) {
        let layer = self.layers.entry(layer_id).or_default();
        match delta {
            ScrollDelta::Pixel(dx, dy) => {
                match phase {
                    ScrollPhase::Started => {
                        layer.in_gesture = true;
                        layer.smooth_target = [None, None];
                        layer.snapping_back = [false, false];
                        layer.velocity = [0.0, 0.0];
                        layer.sync_raw_from_visual();
                    }
                    ScrollPhase::Moved => {
                        if !layer.in_gesture {
                            layer.in_gesture = true;
                            layer.smooth_target = [None, None];
                            layer.snapping_back = [false, false];
                            layer.velocity = [0.0, 0.0];
                            layer.sync_raw_from_visual();
                        }
                    }
                    ScrollPhase::Ended | ScrollPhase::Cancelled => {
                        if !layer.in_gesture {
                            layer.sync_raw_from_visual();
                        }
                    }
                }

                let d = [dx, dy];
                for (axis, &delta_axis) in d.iter().enumerate() {
                    if delta_axis != 0.0 {
                        layer.raw_offset[axis] += delta_axis;
                        let max = layer.max_scroll[axis];
                        let dim = layer.viewport_size[axis].max(1.0);
                        let raw = layer.raw_offset[axis];
                        layer.offset[axis] = if raw < 0.0 {
                            rubber_band_offset(raw, dim)
                        } else if raw > max {
                            max + rubber_band_offset(raw - max, dim)
                        } else {
                            raw
                        };
                    }
                }

                if matches!(phase, ScrollPhase::Ended | ScrollPhase::Cancelled) {
                    layer.in_gesture = false;
                    for axis in 0..2 {
                        if layer.is_overscrolled_axis(axis) {
                            layer.snapping_back[axis] = true;
                            layer.smooth_target[axis] = None;
                        } else {
                            let clamped = layer.offset[axis].clamp(0.0, layer.max_scroll[axis]);
                            layer.offset[axis] = clamped;
                            layer.raw_offset[axis] = clamped;
                        }
                    }
                }
                layer.mark_dirty_if_clamped_changed();
            }
            ScrollDelta::Line(lx, ly) => {
                layer.in_gesture = false;
                let deltas = [lx * LINE_SCROLL_PX, ly * LINE_SCROLL_PX];
                for (axis, &px_delta) in deltas.iter().enumerate() {
                    if px_delta == 0.0 {
                        continue;
                    }
                    let max = layer.max_scroll[axis];
                    if max <= 0.0 {
                        continue;
                    }
                    let base = layer.smooth_target[axis]
                        .unwrap_or_else(|| layer.offset[axis].clamp(0.0, max));
                    let next_target = (base + px_delta).clamp(0.0, max);
                    let remaining = next_target - layer.offset[axis];
                    if remaining.abs() < SETTLE_POS_EPS {
                        layer.offset[axis] = next_target;
                        layer.raw_offset[axis] = next_target;
                        layer.smooth_target[axis] = None;
                        layer.velocity[axis] = 0.0;
                    } else {
                        layer.smooth_target[axis] = Some(next_target);
                        layer.snapping_back[axis] = false;
                        // Impart an immediate velocity impulse capped below `omega * remaining`
                        // so the critically-damped spring accelerates snappily with zero overshoot.
                        let max_no_overshoot_vel = LINE_SPRING_OMEGA * remaining.abs() * 0.85;
                        let impulse = px_delta * (LINE_SPRING_OMEGA * 0.5);
                        let combined = layer.velocity[axis] + impulse;
                        layer.velocity[axis] = if remaining > 0.0 {
                            combined.clamp(0.0, max_no_overshoot_vel)
                        } else {
                            combined.clamp(-max_no_overshoot_vel, 0.0)
                        };
                    }
                }
            }
        }
    }

    /// Injects free momentum velocity (CSS px/s) on a layer (e.g., after a fast gesture fling).
    pub fn apply_momentum(&mut self, layer_id: usize, vx: f32, vy: f32) {
        let layer = self.layers.entry(layer_id).or_default();
        layer.in_gesture = false;
        layer.smooth_target = [None, None];
        layer.velocity = [
            if vx.is_finite() { vx } else { 0.0 },
            if vy.is_finite() { vy } else { 0.0 },
        ];
        for axis in 0..2 {
            if layer.is_overscrolled_axis(axis) {
                layer.snapping_back[axis] = true;
            }
        }
    }

    /// Returns `true` if any layer has an active spring, snap-back, or momentum velocity.
    ///
    /// When `false`, the `winit` compositor loop can sleep in `ControlFlow::Wait` (0% idle CPU).
    pub fn is_animating(&self) -> bool {
        self.layers.values().any(ScrollLayerState::is_animating)
    }

    /// Advances all active scroll physics by `dt_secs` and returns `(layer_id, new_offset)`
    /// for every layer whose visual scroll offset changed on this tick.
    pub fn step(&mut self, dt_secs: f32) -> Vec<(usize, [f32; 2])> {
        if !dt_secs.is_finite() || dt_secs <= 0.0 {
            return Vec::new();
        }
        let dt = dt_secs.min(0.1);
        let mut updates = Vec::new();

        for (&layer_id, layer) in &mut self.layers {
            if layer.in_gesture {
                continue;
            }
            let prev = layer.offset;

            for axis in 0..2 {
                let max = layer.max_scroll[axis];
                if let Some(target) = layer.smooth_target[axis] {
                    let (new_pos, new_vel) = step_critically_damped_spring(
                        layer.offset[axis],
                        layer.velocity[axis],
                        target,
                        LINE_SPRING_OMEGA,
                        dt,
                    );
                    if (new_pos - target).abs() < SETTLE_POS_EPS && new_vel.abs() < SETTLE_VEL_EPS {
                        layer.offset[axis] = target;
                        layer.raw_offset[axis] = target;
                        layer.velocity[axis] = 0.0;
                        layer.smooth_target[axis] = None;
                    } else {
                        layer.offset[axis] = new_pos;
                        layer.raw_offset[axis] = new_pos;
                        layer.velocity[axis] = new_vel;
                    }
                } else if layer.snapping_back[axis] || layer.is_overscrolled_axis(axis) {
                    let target = layer.offset[axis].clamp(0.0, max);
                    let (new_pos, new_vel) = step_critically_damped_spring(
                        layer.offset[axis],
                        layer.velocity[axis],
                        target,
                        SNAP_BACK_OMEGA,
                        dt,
                    );
                    if (new_pos - target).abs() < SETTLE_POS_EPS && new_vel.abs() < SETTLE_VEL_EPS {
                        layer.offset[axis] = target;
                        layer.raw_offset[axis] = target;
                        layer.velocity[axis] = 0.0;
                        layer.snapping_back[axis] = false;
                    } else {
                        layer.offset[axis] = new_pos;
                        layer.raw_offset[axis] = new_pos;
                        layer.velocity[axis] = new_vel;
                        layer.snapping_back[axis] = true;
                    }
                } else if layer.velocity[axis].abs() >= SETTLE_VEL_EPS {
                    let v0 = layer.velocity[axis];
                    let decay = (-MOMENTUM_DECAY_RATE * dt).exp();
                    let displacement = v0 * (1.0 - decay) / MOMENTUM_DECAY_RATE;
                    let next_pos = layer.offset[axis] + displacement;
                    let next_vel = v0 * decay;

                    if next_pos < 0.0 || next_pos > max {
                        let boundary = next_pos.clamp(0.0, max);
                        let overshoot = next_pos - boundary;
                        let dim = layer.viewport_size[axis].max(1.0);
                        layer.offset[axis] = boundary + rubber_band_offset(overshoot, dim);
                        layer.raw_offset[axis] = layer.offset[axis];
                        layer.velocity[axis] = next_vel * 0.25;
                        layer.snapping_back[axis] = true;
                    } else if next_vel.abs() < SETTLE_VEL_EPS {
                        layer.offset[axis] = next_pos;
                        layer.raw_offset[axis] = next_pos;
                        layer.velocity[axis] = 0.0;
                    } else {
                        layer.offset[axis] = next_pos;
                        layer.raw_offset[axis] = next_pos;
                        layer.velocity[axis] = next_vel;
                    }
                } else {
                    layer.velocity[axis] = 0.0;
                }
            }

            if (layer.offset[0] - prev[0]).abs() > 1e-6 || (layer.offset[1] - prev[1]).abs() > 1e-6
            {
                layer.mark_dirty_if_clamped_changed();
                updates.push((layer_id, layer.offset));
            }
        }

        updates.sort_by_key(|&(id, _)| id);
        updates
    }

    /// Drains all layers whose clamped DOM scroll offset has changed since the last Engine sync.
    pub fn take_dirty_commits(&mut self) -> Vec<(usize, [f32; 2])> {
        let mut commits = Vec::new();
        for (&layer_id, layer) in &mut self.layers {
            if layer.dirty_commit {
                let clamped = layer.clamped_offset();
                layer.last_committed = clamped;
                layer.dirty_commit = false;
                commits.push((layer_id, clamped));
            }
        }
        commits.sort_by_key(|&(id, _)| id);
        commits
    }

    /// Throttled version of [`Self::take_dirty_commits`] that coalesces high-rate 120–240Hz ticks
    /// to at most once per `commit_interval_ms` while animating, flushing immediately once settled.
    pub fn take_dirty_commits_throttled(&mut self, now_ms: f64) -> Vec<(usize, [f32; 2])> {
        let animating = self.is_animating();
        if animating
            && let Some(last) = self.last_commit_ms
            && (now_ms - last) < self.commit_interval_ms
        {
            return Vec::new();
        }
        let commits = self.take_dirty_commits();
        if !commits.is_empty() {
            self.last_commit_ms = Some(now_ms);
        }
        commits
    }
}

/// CSS timing function for compositor-driven transitions.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Easing {
    Linear,
    Ease,
    EaseIn,
    EaseOut,
    EaseInOut,
    CubicBezier(f32, f32, f32, f32),
}

impl Easing {
    /// Evaluates the easing curve at normalized time `t` in `[0.0, 1.0]`.
    pub fn sample(self, t: f32) -> f32 {
        if t <= 0.0 {
            return 0.0;
        }
        if t >= 1.0 {
            return 1.0;
        }
        match self {
            Self::Linear => t,
            Self::Ease => sample_cubic_bezier(0.25, 0.1, 0.25, 1.0, t),
            Self::EaseIn => sample_cubic_bezier(0.42, 0.0, 1.0, 1.0, t),
            Self::EaseOut => sample_cubic_bezier(0.0, 0.0, 0.58, 1.0, t),
            Self::EaseInOut => sample_cubic_bezier(0.42, 0.0, 0.58, 1.0, t),
            Self::CubicBezier(x1, y1, x2, y2) => sample_cubic_bezier(x1, y1, x2, y2, t),
        }
    }
}

/// Evaluates a standard CSS `cubic-bezier(x1, y1, x2, y2)` at input `x` in `(0, 1)`.
pub fn sample_cubic_bezier(x1: f32, y1: f32, x2: f32, y2: f32, x: f32) -> f32 {
    if x <= 0.0 {
        return 0.0;
    }
    if x >= 1.0 {
        return 1.0;
    }
    let cx = 3.0 * x1;
    let bx = 3.0 * (x2 - x1) - cx;
    let ax = 1.0 - cx - bx;

    let cy = 3.0 * y1;
    let by = 3.0 * (y2 - y1) - cy;
    let ay = 1.0 - cy - by;

    let sample_x = |u: f32| ((ax * u + bx) * u + cx) * u;
    let sample_dx = |u: f32| (3.0 * ax * u + 2.0 * bx) * u + cx;
    let sample_y = |u: f32| ((ay * u + by) * u + cy) * u;

    // Newton-Raphson iterations for fast quadratic convergence.
    let mut u = x;
    for _ in 0..8 {
        let err = sample_x(u) - x;
        if err.abs() < 1e-6 {
            return sample_y(u);
        }
        let d = sample_dx(u);
        if d.abs() < 1e-6 {
            break;
        }
        u = (u - err / d).clamp(0.0, 1.0);
    }

    // Bisection fallback guarantees convergence for steep curves.
    let mut lo = 0.0f32;
    let mut hi = 1.0f32;
    u = x;
    for _ in 0..20 {
        let val = sample_x(u);
        if (val - x).abs() < 1e-6 {
            break;
        }
        if val < x {
            lo = u;
        } else {
            hi = u;
        }
        u = 0.5 * (lo + hi);
    }
    sample_y(u)
}

/// Animated CSS compositor property payload.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TransitionValue {
    Opacity { from: f32, to: f32 },
    Translate { from: [f32; 2], to: [f32; 2] },
}

impl TransitionValue {
    fn kind(self) -> TransitionKind {
        match self {
            Self::Opacity { .. } => TransitionKind::Opacity,
            Self::Translate { .. } => TransitionKind::Translate,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum TransitionKind {
    Opacity,
    Translate,
}

/// A single active CSS transition track evaluated on the compositor thread at 120–240Hz.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TransitionTrack {
    pub layer_id: usize,
    pub start_ms: f64,
    pub delay_ms: f64,
    pub duration_ms: f64,
    pub easing: Easing,
    pub value: TransitionValue,
}

impl TransitionTrack {
    /// Returns normalized progress in `[0.0, 1.0]` and whether the transition has completed.
    pub fn progress(&self, now_ms: f64) -> (f32, bool) {
        let elapsed = now_ms - (self.start_ms + self.delay_ms);
        if elapsed < 0.0 {
            return (0.0, false);
        }
        if self.duration_ms <= 0.0 || elapsed >= self.duration_ms {
            return (1.0, true);
        }
        let t = (elapsed / self.duration_ms) as f32;
        (t.clamp(0.0, 1.0), false)
    }

    /// Samples the eased transition value at `now_ms`.
    pub fn sample_eased(&self, now_ms: f64) -> (f32, bool) {
        let (t, done) = self.progress(now_ms);
        let eased = if done { 1.0 } else { self.easing.sample(t) };
        (eased, done)
    }
}

/// Latest sampled CSS transition outputs for a compositor layer.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LayerTransitionSample {
    pub opacity: Option<f32>,
    pub translate: Option<[f32; 2]>,
}

/// Manages active CSS `opacity` and `translate` transitions without touching V8/JS.
#[derive(Debug, Default)]
pub struct TransitionController {
    tracks: Vec<TransitionTrack>,
    samples: HashMap<usize, LayerTransitionSample>,
}

impl TransitionController {
    pub fn new() -> Self {
        Self::default()
    }

    /// Starts or replaces a transition track for `(track.layer_id, property_kind)`.
    pub fn add_track(&mut self, track: TransitionTrack) {
        let kind = track.value.kind();
        self.tracks
            .retain(|t| !(t.layer_id == track.layer_id && t.value.kind() == kind));
        self.tracks.push(track);
    }

    /// Convenience helper to start an `opacity` transition on `layer_id`.
    #[allow(clippy::too_many_arguments)]
    pub fn start_opacity(
        &mut self,
        layer_id: usize,
        from: f32,
        to: f32,
        start_ms: f64,
        delay_ms: f64,
        duration_ms: f64,
        easing: Easing,
    ) {
        self.add_track(TransitionTrack {
            layer_id,
            start_ms,
            delay_ms,
            duration_ms,
            easing,
            value: TransitionValue::Opacity { from, to },
        });
    }

    /// Convenience helper to start a `translate(x, y)` transition on `layer_id`.
    #[allow(clippy::too_many_arguments)]
    pub fn start_translate(
        &mut self,
        layer_id: usize,
        from: [f32; 2],
        to: [f32; 2],
        start_ms: f64,
        delay_ms: f64,
        duration_ms: f64,
        easing: Easing,
    ) {
        self.add_track(TransitionTrack {
            layer_id,
            start_ms,
            delay_ms,
            duration_ms,
            easing,
            value: TransitionValue::Translate { from, to },
        });
    }

    /// Cancels all active transitions for `layer_id` and clears its cached sample.
    pub fn cancel_layer(&mut self, layer_id: usize) {
        self.tracks.retain(|t| t.layer_id != layer_id);
        self.samples.remove(&layer_id);
    }

    /// Advances all active transitions to `now_ms`, pruning tracks that have completed.
    ///
    /// Returns `true` if any layer sample was updated on this tick.
    pub fn step(&mut self, now_ms: f64) -> bool {
        if self.tracks.is_empty() {
            return false;
        }
        let mut changed = false;
        let mut remaining = Vec::with_capacity(self.tracks.len());

        for track in self.tracks.drain(..) {
            let (eased, done) = track.sample_eased(now_ms);
            let entry = self.samples.entry(track.layer_id).or_default();
            match track.value {
                TransitionValue::Opacity { from, to } => {
                    let val = from + (to - from) * eased;
                    if entry.opacity.is_none_or(|prev| (prev - val).abs() > 1e-6) {
                        entry.opacity = Some(val);
                        changed = true;
                    }
                }
                TransitionValue::Translate { from, to } => {
                    let val = [
                        from[0] + (to[0] - from[0]) * eased,
                        from[1] + (to[1] - from[1]) * eased,
                    ];
                    if entry.translate.is_none_or(|prev| {
                        (prev[0] - val[0]).abs() > 1e-6 || (prev[1] - val[1]).abs() > 1e-6
                    }) {
                        entry.translate = Some(val);
                        changed = true;
                    }
                }
            }
            if !done {
                remaining.push(track);
            } else {
                changed = true;
            }
        }

        self.tracks = remaining;
        changed
    }

    /// Returns `true` while any CSS transition track is still running or awaiting its delay.
    pub fn is_animating(&self) -> bool {
        !self.tracks.is_empty()
    }

    /// Returns the most recently sampled transition values for `layer_id`.
    pub fn sample_layer(&self, layer_id: usize) -> Option<LayerTransitionSample> {
        self.samples.get(&layer_id).copied()
    }

    /// Returns the most recently sampled `opacity` for `layer_id`, if any.
    pub fn opacity(&self, layer_id: usize) -> Option<f32> {
        self.samples.get(&layer_id).and_then(|s| s.opacity)
    }

    /// Returns the most recently sampled `translate` for `layer_id`, if any.
    pub fn translate(&self, layer_id: usize) -> Option<[f32; 2]> {
        self.samples.get(&layer_id).and_then(|s| s.translate)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rubber_band_clamps_asymptotically_and_preserves_symmetry() {
        let dim = 600.0;
        assert_eq!(rubber_band_offset(0.0, dim), 0.0);

        let small = rubber_band_offset(10.0, dim);
        assert!(small > 0.0 && small < 10.0);
        assert!((small - 5.45).abs() < 0.2);

        let medium = rubber_band_offset(200.0, dim);
        let huge = rubber_band_offset(100_000.0, dim);
        assert!(small < medium);
        assert!(medium < huge);
        assert!(huge < dim, "rubber-band must never exceed viewport dimension");

        // Odd symmetry for top vs bottom overscroll.
        assert!((rubber_band_offset(-150.0, dim) + rubber_band_offset(150.0, dim)).abs() < 1e-5);
    }

    #[test]
    fn overscroll_snap_back_converges_to_exact_rest_at_120hz() {
        let mut ctrl = ScrollController::new();
        ctrl.configure_layer(1, [0.0, 500.0], [800.0, 600.0]);

        // Pull 120px past top edge during trackpad gesture.
        ctrl.apply_scroll(1, ScrollDelta::Pixel(0.0, -120.0), ScrollPhase::Started);
        let overscrolled = ctrl.offset(1)[1];
        assert!(overscrolled < 0.0 && overscrolled > -120.0);

        // Release finger -> snap-back spring activates.
        ctrl.apply_scroll(1, ScrollDelta::Pixel(0.0, 0.0), ScrollPhase::Ended);
        assert!(ctrl.is_animating());

        let dt = 1.0 / 120.0;
        let mut steps = 0;
        while ctrl.is_animating() && steps < 300 {
            let _ = ctrl.step(dt);
            steps += 1;
        }
        assert!(
            !ctrl.is_animating(),
            "snap-back should settle to rest so main loop drops to ControlFlow::Wait"
        );
        assert_eq!(ctrl.offset(1), [0.0, 0.0]);
        assert!(steps > 5 && steps < 240);
    }

    #[test]
    fn line_wheel_creates_impulse_velocity_and_converges_without_overshoot() {
        let mut ctrl = ScrollController::new();
        ctrl.configure_layer(2, [0.0, 1000.0], [800.0, 600.0]);

        // 3 wheel lines down -> target = 120.0 CSS px.
        ctrl.apply_scroll(2, ScrollDelta::Line(0.0, 3.0), ScrollPhase::Moved);
        assert!(ctrl.is_animating());
        assert!(
            ctrl.velocity(2)[1] > 0.0,
            "line wheel should impart immediate positive velocity impulse"
        );

        let dt = 1.0 / 240.0;
        let mut max_seen = 0.0f32;
        let mut steps = 0;
        while ctrl.is_animating() && steps < 600 {
            let updates = ctrl.step(dt);
            if let Some(&(_, off)) = updates.iter().find(|&&(id, _)| id == 2) {
                max_seen = max_seen.max(off[1]);
            }
            steps += 1;
        }

        assert!(!ctrl.is_animating(), "line scroll spring must reach rest");
        assert!((ctrl.offset(2)[1] - 120.0).abs() < 1e-4);
        assert!(
            max_seen <= 120.05,
            "critically-damped spring must not overshoot target (saw {max_seen})"
        );
    }

    #[test]
    fn momentum_decays_and_throttled_commits_flush_on_settle() {
        let mut ctrl = ScrollController::new();
        ctrl.configure_layer(3, [0.0, 2000.0], [800.0, 600.0]);
        ctrl.set_commit_interval_ms(16.0);

        ctrl.apply_momentum(3, 0.0, 800.0);
        assert!(ctrl.is_animating());

        // First tick at t=4ms commits immediately (no previous commit).
        let _ = ctrl.step(1.0 / 240.0);
        let c1 = ctrl.take_dirty_commits_throttled(4.0);
        assert_eq!(c1.len(), 1);
        assert!(c1[0].1[1] > 0.0);

        // Next tick at t=8ms (< 16ms throttle window) should be coalesced.
        let _ = ctrl.step(1.0 / 240.0);
        assert!(ctrl.take_dirty_commits_throttled(8.0).is_empty());

        // Advance until settled.
        let mut t = 8.0;
        let mut steps = 0;
        while ctrl.is_animating() && steps < 1000 {
            let _ = ctrl.step(1.0 / 120.0);
            t += 1000.0 / 120.0;
            steps += 1;
        }
        assert!(!ctrl.is_animating());
        assert!(ctrl.offset(3)[1] > 200.0 && ctrl.offset(3)[1] <= 2000.0);

        // Once settled, throttled commit flushes immediately even if within interval.
        let final_commits = ctrl.take_dirty_commits_throttled(t + 1.0);
        assert_eq!(final_commits, vec![(3, ctrl.offset(3))]);
        assert!(ctrl.take_dirty_commits().is_empty());
    }

    #[test]
    fn transitions_interpolate_opacity_and_translate_with_delay_and_easing() {
        let mut tc = TransitionController::new();
        assert!(!tc.is_animating());

        tc.start_opacity(10, 0.0, 1.0, 100.0, 50.0, 200.0, Easing::EaseOut);
        tc.start_translate(
            10,
            [0.0, 40.0],
            [100.0, 0.0],
            100.0,
            0.0,
            200.0,
            Easing::CubicBezier(0.25, 0.1, 0.25, 1.0),
        );
        assert!(tc.is_animating());

        // During opacity delay (t=125ms): opacity holds 0.0, translate is at t=0.125.
        assert!(tc.step(125.0));
        assert_eq!(tc.opacity(10), Some(0.0));
        let tr_early = tc.translate(10).unwrap();
        assert!(tr_early[0] > 0.0 && tr_early[0] < 50.0);
        assert!(tr_early[1] < 40.0 && tr_early[1] > 20.0);

        // Midpoint of opacity (t=250ms, progress=0.5): EaseOut is ahead of linear (> 0.5).
        assert!(tc.step(250.0));
        let mid_opacity = tc.opacity(10).unwrap();
        assert!(
            mid_opacity > 0.5 && mid_opacity < 1.0,
            "EaseOut at t=0.5 should exceed 0.5, got {mid_opacity}"
        );

        // At t=300ms translate completes, opacity still has 50ms left.
        assert!(tc.step(300.0));
        assert_eq!(tc.translate(10), Some([100.0, 0.0]));
        assert!(tc.is_animating());

        // At t=350ms opacity completes -> controller stops animating.
        assert!(tc.step(350.0));
        assert_eq!(tc.opacity(10), Some(1.0));
        assert!(!tc.is_animating());
        assert!(!tc.step(400.0));
    }
}
