//! A frame meter: whether a screen is smooth, and the frames that were missed getting there.
//!
//! The library can decide which pipeline draws a batch. It cannot see the frames those batches land
//! in: that clock belongs to the platform, `Choreographer` on Android and `CADisplayLink` on Apple.
//! What the library can own is the arithmetic — take the vsync stamps the host already has, turn them
//! into intervals, and answer the percentiles and the missed frames that say whether a screen
//! stuttered. That is this module, and it is deliberately nothing else.
//!
//! Four decisions shape it, and each was taken against a friendlier alternative.
//!
//! **The clock is the host's.** [`FrameMeter::record`] takes a timestamp the platform produced, never
//! one this library read itself. A clock read inside the frame path would measure the library rather
//! than the screen, and would add the very pause it exists to detect.
//!
//! **The target is declared, not assumed.** A meter is opened with the refresh period its host
//! measured from the display, so "a missed frame" means what that display says it means. A 120 Hz
//! panel shown a 60 Hz animation is judged against the target its host chose, and nothing here
//! pretends to know better than the host that asked.
//!
//! **Every frame number describes the same window.** The samples live in a bounded ring, so a meter
//! left running for an hour describes the last few seconds of it. The percentiles, the worst frame,
//! the janky count and the dropped count are all taken over that one window, which is what lets them
//! be read together. A caller that wants a different window calls [`FrameMeter::reset`].
//!
//! **A missed frame is counted in periods, not impressions.** An interval is rounded to the nearest
//! whole refresh period and every period beyond the first is a frame the display did not get. That is
//! a number a reader can hold a stopwatch against, which a "smoothness score" would not be.

/// The number of values a report is made of, in the order [`FrameStats::fields`] writes them.
///
/// It is a constant rather than a computed length because the order is a contract: the C header, the
/// Kotlin adapter and the JavaScript facade each read these by position, and a field inserted in the
/// middle would silently relabel every one after it. Appending is the only compatible change, and it
/// is the one that bumps the ABI.
pub const METER_FIELDS: usize = 13;

/// How many intervals a meter keeps when its host does not say.
///
/// Four seconds at 60 Hz. Long enough that a stutter inside the window is still there after the
/// stutter has passed, and short enough that the numbers describe the screen as it is now rather than
/// as it was a minute ago.
pub const DEFAULT_CAPACITY: usize = 240;

/// The period a meter falls back to when its host declares none.
///
/// 60 Hz, and it is a fallback rather than a default: a host that cannot say what its display runs at
/// has not answered the question, and this is the reading that makes every other number meaningful.
const FALLBACK_PERIOD_NS: u64 = 16_666_667;

/// The longest interval that is still a frame, in refresh periods.
///
/// Half a second at 60 Hz, a quarter at 120. `Choreographer` and `CADisplayLink` stop posting while an
/// application is in the background, so the first stamp after a return is separated from the last by
/// however long the person was elsewhere. That gap is not a frame that took eight seconds, and letting
/// it into the window would make the worst interval and the dropped count describe a phone in a
/// pocket. It is counted as a gap instead, which is the honest reading: the meter has nothing to say
/// about the frames nobody asked it to draw.
const MAX_INTERVAL_PERIODS: u64 = 30;

/// What a meter has seen, as one report.
///
/// Every field below is a plain count or a plain duration. Nothing here is a ratio, an index or a
/// score: those compress, and the caller who wants one can divide two of these to get it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameStats {
    /// How many intervals the report is taken over, which is at most the meter's capacity.
    pub frames: u64,
    /// The refresh period the meter was opened with, in nanoseconds. This is the bar a missed frame
    /// is counted against.
    pub target_ns: u64,
    /// The median interval, in nanoseconds.
    pub p50_ns: u64,
    /// The interval at or above which ninety-five percent of frames fall, in nanoseconds.
    pub p95_ns: u64,
    /// The interval at or above which ninety-nine percent of frames fall, in nanoseconds.
    pub p99_ns: u64,
    /// The longest interval in the window, in nanoseconds.
    pub worst_ns: u64,
    /// How many intervals in the window missed at least one refresh period.
    pub jank: u64,
    /// How many refresh periods the display did not get, summed over the window.
    pub dropped: u64,
    /// How many critical windows have been closed since the last reset.
    pub windows: u64,
    /// How many intervals were recorded inside a critical window, since the last reset.
    pub window_frames: u64,
    /// How many of those were janky, since the last reset.
    pub window_jank: u64,
    /// The longest interval recorded inside a critical window, since the last reset.
    pub window_worst_ns: u64,
    /// How many intervals were too long to be frames — the meter was not being fed between them.
    ///
    /// A backgrounded application is the usual cause, and it is counted rather than folded into the
    /// window above: a phone in a pocket is not a stutter, and a report that called it one would be
    /// describing a device that was never asked to draw anything. Like the window counts, it is
    /// taken since the last reset, so a session can say how often the meter was left without food.
    pub gaps: u64,
}

impl FrameStats {
    /// The report as the fixed sequence the ABI writes, in the order [`METER_FIELDS`] documents.
    ///
    /// This is the only place the order is written down on the Rust side. The header and the two
    /// platform adapters read the same sequence by position, so a change here is a change to all of
    /// them and to the ABI number that covers them.
    pub fn fields(self) -> [u64; METER_FIELDS] {
        [
            self.frames,
            self.target_ns,
            self.p50_ns,
            self.p95_ns,
            self.p99_ns,
            self.worst_ns,
            self.jank,
            self.dropped,
            self.windows,
            self.window_frames,
            self.window_jank,
            self.window_worst_ns,
            self.gaps,
        ]
    }
}

/// A frame meter: the intervals of the last few seconds, and the arithmetic over them.
///
/// Single threaded by construction. A meter is fed from the thread that receives the display's vsync
/// callbacks — the main thread on both platforms — so the caller that owns that thread owns the
/// meter, and no lock is taken on a path a frame is waiting on.
#[derive(Debug)]
pub struct FrameMeter {
    target_ns: u64,
    capacity: usize,
    samples: Vec<u64>,
    cursor: usize,
    previous: Option<u64>,
    open: bool,
    windows: u64,
    window_frames: u64,
    window_jank: u64,
    window_worst_ns: u64,
    gaps: u64,
}

impl FrameMeter {
    /// A meter that judges frames against `target_period_ns`.
    ///
    /// A period of zero is not a period, so it is replaced by the 60 Hz fallback rather than accepted
    /// and divided by: a host that passed zero has told this meter nothing about its display, and a
    /// division by it would be the worst way to find that out.
    pub fn new(target_period_ns: u64) -> Self {
        Self::with_capacity(target_period_ns, DEFAULT_CAPACITY)
    }

    /// A meter that keeps `capacity` intervals, for a caller that wants a longer or shorter window.
    ///
    /// A capacity of zero would make every percentile meaningless, so it is raised to one: a report
    /// over a single frame is honest, and a report over none is not.
    pub fn with_capacity(target_period_ns: u64, capacity: usize) -> Self {
        Self {
            target_ns: if target_period_ns == 0 {
                FALLBACK_PERIOD_NS
            } else {
                target_period_ns
            },
            capacity: capacity.max(1),
            samples: Vec::with_capacity(capacity.max(1)),
            cursor: 0,
            previous: None,
            open: false,
            windows: 0,
            window_frames: 0,
            window_jank: 0,
            window_worst_ns: 0,
            gaps: 0,
        }
    }

    /// The refresh period this meter judges against, in nanoseconds.
    pub fn target_ns(&self) -> u64 {
        self.target_ns
    }

    /// Tells the meter a frame was presented at `frame_time_ns`.
    ///
    /// The first stamp only starts the clock: an interval needs two, so the call that sets the origin
    /// contributes nothing and is not counted. A stamp that is not later than the one before it is
    /// ignored as an interval, because a clock that stood still or went backwards is not evidence of a
    /// frame, and the stamp still becomes the origin so the next honest one is measured from it.
    ///
    /// An interval longer than [`MAX_INTERVAL_PERIODS`] refresh periods is not a frame either: the
    /// meter was not being fed between the two stamps, which is what a backgrounded application looks
    /// like from here. It is counted as a gap so the pause is visible, and left out of the window so
    /// it cannot be mistaken for a stutter.
    pub fn record(&mut self, frame_time_ns: u64) {
        if let Some(previous) = self.previous {
            if frame_time_ns > previous {
                let interval = frame_time_ns - previous;
                if interval > self.max_interval_ns() {
                    self.gaps += 1;
                } else {
                    let missed = missed_periods(interval, self.target_ns);
                    if self.open {
                        self.window_frames += 1;
                        self.window_jank += u64::from(missed > 0);
                        self.window_worst_ns = self.window_worst_ns.max(interval);
                    }
                    if self.samples.len() < self.capacity {
                        self.samples.push(interval);
                    } else {
                        self.samples[self.cursor] = interval;
                        self.cursor = (self.cursor + 1) % self.capacity;
                    }
                }
            }
        }
        self.previous = Some(frame_time_ns);
    }

    /// The longest interval this meter will accept as a frame, in nanoseconds.
    fn max_interval_ns(&self) -> u64 {
        self.target_ns.saturating_mul(MAX_INTERVAL_PERIODS)
    }

    /// Opens a critical window: a stretch of frames that must not stutter.
    ///
    /// A window is opened by the host around the work it cares about — a keyboard opening, a tab
    /// being switched, a violent scroll — so the report can say whether the frames that mattered were
    /// the ones that were dropped. Opening a window inside another does nothing: the frame that
    /// matters is the outermost stretch, and nesting would only make the count of windows a count of
    /// calls.
    pub fn begin_window(&mut self) {
        self.open = true;
    }

    /// Closes a critical window, counting it when one was open.
    pub fn end_window(&mut self) {
        if self.open {
            self.open = false;
            self.windows += 1;
        }
    }

    /// Whether a critical window is open, which is what lets a caller avoid double-counting one that
    /// a gesture already opened.
    pub fn window_open(&self) -> bool {
        self.open
    }

    /// Forgets every sample and every count, keeping the target and the capacity.
    pub fn reset(&mut self) {
        self.samples.clear();
        self.cursor = 0;
        self.previous = None;
        self.open = false;
        self.windows = 0;
        self.window_frames = 0;
        self.window_jank = 0;
        self.window_worst_ns = 0;
        self.gaps = 0;
    }

    /// The report: every frame number over the samples held, every window number since the last reset.
    pub fn stats(&self) -> FrameStats {
        let mut sorted = self.samples.clone();
        sorted.sort_unstable();

        // The janky and dropped counts are recomputed from the window rather than accumulated, so
        // that they describe exactly the same frames the percentiles do. A running total would keep
        // counting frames the ring has already forgotten, and the two halves of one report would
        // then disagree about which seconds they are talking about.
        let mut jank = 0u64;
        let mut dropped = 0u64;
        for interval in &sorted {
            let missed = missed_periods(*interval, self.target_ns);
            if missed > 0 {
                jank += 1;
                dropped += missed;
            }
        }

        FrameStats {
            frames: sorted.len() as u64,
            target_ns: self.target_ns,
            p50_ns: percentile(&sorted, 50),
            p95_ns: percentile(&sorted, 95),
            p99_ns: percentile(&sorted, 99),
            worst_ns: sorted.last().copied().unwrap_or(0),
            jank,
            dropped,
            windows: self.windows,
            window_frames: self.window_frames,
            window_jank: self.window_jank,
            window_worst_ns: self.window_worst_ns,
            gaps: self.gaps,
        }
    }
}

/// How many whole refresh periods an interval covers beyond the first.
///
/// The rounding is what makes this readable: an interval half a period late is the display's jitter
/// and not a lost frame, while one a period and a half late is a frame that never arrived. `target_ns`
/// must not be zero, which the constructor guarantees.
fn missed_periods(interval_ns: u64, target_ns: u64) -> u64 {
    let periods = interval_ns.saturating_add(target_ns / 2) / target_ns;
    periods.saturating_sub(1)
}

/// The nearest-rank percentile of an ascending slice.
///
/// Nearest rank rather than interpolation, because every number this reports is a real frame someone
/// measured: an interpolated p99 would be a duration no frame ever took, and the report exists to be
/// checked against a stopwatch. An empty slice answers zero, which is what a meter that has seen
/// nothing should say.
fn percentile(sorted: &[u64], percent: u64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let rank = (percent as u128 * sorted.len() as u128).div_ceil(100);
    let index = (rank.max(1) as usize - 1).min(sorted.len() - 1);
    sorted[index]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A meter at 60 Hz, whose frames are given in whole periods.
    const TARGET: u64 = 16_666_667;

    /// Feeds `intervals` to the meter, advancing one clock so consecutive calls stay one stream.
    fn feed(meter: &mut FrameMeter, clock: &mut u64, intervals: &[u64]) {
        for interval in intervals {
            *clock += interval;
            meter.record(*clock);
        }
    }

    #[test]
    fn a_frame_on_target_is_not_a_missed_frame() {
        let mut meter = FrameMeter::with_capacity(TARGET, 16);
        let mut clock = 1_000_000_000u64;
        meter.record(clock);
        feed(&mut meter, &mut clock, &[TARGET; 32]);
        let stats = meter.stats();
        assert_eq!(stats.frames, 16, "the ring keeps its capacity and no more");
        assert_eq!(stats.jank, 0);
        assert_eq!(stats.dropped, 0);
        assert_eq!(stats.p95_ns, TARGET);
        assert_eq!(stats.worst_ns, TARGET);
    }

    #[test]
    fn a_frame_a_period_late_is_one_frame_the_display_did_not_get() {
        let mut meter = FrameMeter::with_capacity(TARGET, 16);
        let mut clock = 1_000_000_000u64;
        meter.record(clock);
        feed(
            &mut meter,
            &mut clock,
            &[TARGET, TARGET * 2, TARGET, TARGET * 3],
        );
        let stats = meter.stats();
        assert_eq!(stats.frames, 4);
        assert_eq!(stats.jank, 2, "two intervals missed at least one period");
        assert_eq!(
            stats.dropped, 3,
            "one on the doubled frame and two on the tripled one"
        );
        assert_eq!(stats.worst_ns, TARGET * 3);
    }

    #[test]
    fn jitter_under_half_a_period_is_not_a_missed_frame() {
        let mut meter = FrameMeter::with_capacity(TARGET, 8);
        let mut clock = 1_000_000_000u64;
        meter.record(clock);
        // A frame a fifth of a period late is the display's own jitter. Counting it would make every
        // meter report a stutter on a screen that never stuttered.
        feed(&mut meter, &mut clock, &[TARGET + TARGET / 5; 8]);
        let stats = meter.stats();
        assert_eq!(stats.jank, 0);
        assert_eq!(stats.dropped, 0);
    }

    #[test]
    fn a_stamp_that_does_not_advance_is_not_an_interval() {
        let mut meter = FrameMeter::with_capacity(TARGET, 8);
        meter.record(1_000);
        meter.record(1_000);
        meter.record(900);
        assert_eq!(
            meter.stats().frames,
            0,
            "neither a repeat nor a step back is a frame"
        );
        meter.record(1_000 + TARGET);
        assert_eq!(meter.stats().frames, 1);
    }

    #[test]
    fn the_percentiles_land_on_frames_that_were_actually_measured() {
        let mut meter = FrameMeter::with_capacity(TARGET, 100);
        let mut clock = 1_000_000_000u64;
        meter.record(clock);
        let mut intervals = vec![TARGET; 95];
        intervals.extend(vec![TARGET * 2; 4]);
        intervals.push(TARGET * 6);
        feed(&mut meter, &mut clock, &intervals);
        let stats = meter.stats();
        assert_eq!(stats.frames, 100);
        assert_eq!(stats.p50_ns, TARGET);
        assert_eq!(
            stats.p95_ns, TARGET,
            "the ninety-fifth frame is still on target"
        );
        assert_eq!(
            stats.p99_ns,
            TARGET * 2,
            "interpolation would have invented a value here"
        );
        assert_eq!(stats.worst_ns, TARGET * 6);
    }

    #[test]
    fn a_critical_window_attributes_the_frames_it_covers() {
        let mut meter = FrameMeter::with_capacity(TARGET, 32);
        let mut clock = 1_000_000_000u64;
        meter.record(clock);
        feed(&mut meter, &mut clock, &[TARGET; 4]);
        meter.begin_window();
        feed(&mut meter, &mut clock, &[TARGET, TARGET * 2, TARGET]);
        meter.end_window();
        feed(&mut meter, &mut clock, &[TARGET; 4]);

        let stats = meter.stats();
        assert_eq!(stats.windows, 1);
        assert_eq!(stats.window_frames, 3, "the frames the window was open for");
        assert_eq!(stats.window_jank, 1, "the doubled frame inside it");
        assert_eq!(stats.window_worst_ns, TARGET * 2);
        assert_eq!(stats.frames, 11);
        assert!(
            stats.window_frames < stats.frames,
            "the window is a part of the report, not all of it"
        );
    }

    #[test]
    fn a_window_opened_twice_is_one_window() {
        let mut meter = FrameMeter::with_capacity(TARGET, 8);
        meter.begin_window();
        meter.begin_window();
        meter.end_window();
        meter.end_window();
        assert_eq!(meter.stats().windows, 1);
        assert!(!meter.window_open());
    }

    #[test]
    fn a_reset_leaves_a_meter_that_has_seen_nothing() {
        let mut meter = FrameMeter::with_capacity(TARGET, 8);
        let mut clock = 1_000_000_000u64;
        meter.record(clock);
        meter.begin_window();
        feed(&mut meter, &mut clock, &[TARGET * 4; 8]);
        meter.reset();
        let stats = meter.stats();
        assert_eq!(stats.frames, 0);
        assert_eq!(stats.dropped, 0);
        assert_eq!(stats.windows, 0);
        assert_eq!(stats.p99_ns, 0);
        assert_eq!(meter.target_ns(), TARGET, "the target survives a reset");
    }

    #[test]
    fn a_period_of_zero_falls_back_rather_than_dividing() {
        let meter = FrameMeter::new(0);
        assert_eq!(meter.target_ns(), FALLBACK_PERIOD_NS);
        let stats = meter.stats();
        assert_eq!(stats.target_ns, FALLBACK_PERIOD_NS);
    }

    #[test]
    fn the_report_is_the_field_order_the_header_documents() {
        let mut meter = FrameMeter::with_capacity(TARGET, 8);
        let mut clock = 1_000_000_000u64;
        meter.record(clock);
        feed(&mut meter, &mut clock, &[TARGET; 4]);
        assert_eq!(
            meter.stats().fields(),
            [4, TARGET, TARGET, TARGET, TARGET, TARGET, 0, 0, 0, 0, 0, 0, 0]
        );
    }

    #[test]
    fn a_pause_the_meter_was_not_fed_through_is_a_gap_and_not_a_frame() {
        let mut meter = FrameMeter::with_capacity(TARGET, 8);
        let mut clock = 1_000_000_000u64;
        meter.record(clock);
        feed(&mut meter, &mut clock, &[TARGET; 3]);
        // Half a minute in the background: eight seconds are not a frame, and nothing above is a
        // division by a period the display never produced.
        clock += 8_000_000_000;
        meter.record(clock);
        feed(&mut meter, &mut clock, &[TARGET; 2]);

        let stats = meter.stats();
        assert_eq!(stats.gaps, 1, "the pause is counted, once");
        assert_eq!(stats.frames, 5, "the pause is not one of the frames");
        assert_eq!(
            stats.worst_ns, TARGET,
            "and it is not the worst frame either"
        );
        assert!(stats.worst_ns < 8_000_000_000);
    }

    #[test]
    fn a_reset_forgets_the_gaps_a_session_collected() {
        let mut meter = FrameMeter::with_capacity(TARGET, 8);
        let mut clock = 1_000_000_000u64;
        meter.record(clock);
        clock += 8_000_000_000;
        meter.record(clock);
        assert_eq!(meter.stats().gaps, 1);
        meter.reset();
        assert_eq!(meter.stats().gaps, 0);
    }
}
