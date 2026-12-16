//! Short age and span words: how long ago, or how long until, in the fewest characters that still read at a glance.
//! Each is one rule that gen3 spelled once (or several modules spelled alike) and gen5 ported apart; the copies' callers
//! now call these. A rule that differs from all of these by one cut-off, one unit or one suffix is its caller's own
//! (`fleetd-infra/tests/one_copy.rs` `AGE_WORDS_KEPT` names each, and why).
//!
//! Every one reads a negative age as zero and cuts the fraction (gen3's `max(0, int(seconds))`); NaN reads zero, as every
//! copy's `as` cast did, where gen3's `int()` raises.

/// Whole seconds as an age, from an integer or a float (a float's fraction is cut; NaN is 0).
pub trait WholeSeconds {
    fn whole_seconds(self) -> i128;
}

macro_rules! whole_seconds_int {
    ($($t:ty),*) => {$(
        impl WholeSeconds for $t {
            fn whole_seconds(self) -> i128 {
                i128::from(self)
            }
        }
    )*};
}
whole_seconds_int!(i8, i16, i32, i64, i128, u8, u16, u32, u64);

impl WholeSeconds for f64 {
    fn whole_seconds(self) -> i128 {
        self as i128
    }
}

/// `45s`, `12m`, `3h`, `2d`: the largest whole unit (gen3 `console.py ago_words`, fleetd/console.py:311-318). Moved
/// here 12-08 from fleetd-console render.rs, which re-exports it; folded onto it: fleetd-bones loops/ratings.rs
/// `format_span` and stack_pass/mod.rs `span_words`.
pub fn ago_words<T: WholeSeconds>(seconds: T) -> String {
    let s = seconds.whole_seconds().max(0);
    for (size, unit) in [(86_400, "d"), (3600, "h"), (60, "m")] {
        if s >= size {
            return format!("{}{unit}", s / size);
        }
    }
    format!("{s}s")
}

/// `45s`, `12m`, `3h05m`: whole seconds under a minute, whole minutes under an hour, else hours and zero-padded minutes,
/// however many hours (gen3 `capacity._age`, which `modetell` and `orcaread` also spelled as `_age`). Folded onto it
/// 12-08: fleetd-planner modetell.rs `age`, orcaread.rs `age_words` and rooms.rs `age`.
pub fn age_hm(seconds: f64) -> String {
    let s = seconds.max(0.0) as i64;
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m", s / 60)
    } else {
        format!("{}h{:02}m", s / 3600, s % 3600 / 60)
    }
}

/// [`age_hm`] below 48 hours, then days and zero-padded hours, `2d03h` (gen3 `poolfold._age`, `usagestated._age`, the
/// pace schema's `age_str` and `stated._age`). Folded onto it 12-08: fleetd-planner creds.rs `read_age`, stated.rs `age`,
/// rooms.rs `fage` and burn/read.rs `poolfold_age` (which read `1.5h` where gen3 poolfold reads `1h30m`), and fleetd-seats
/// gather.rs `stated_age`.
pub fn age_dh(seconds: f64) -> String {
    let s = seconds.max(0.0) as i64;
    if s < 48 * 3600 {
        age_hm(seconds)
    } else {
        format!("{}d{:02}h", s / 86_400, s % 86_400 / 3600)
    }
}

/// `0m`, `12m`, `3h05m`: [`age_hm`] without a seconds word (under a minute reads `0m`). Folded onto it 12-08: fleetd-bones
/// ops_passes.rs `fmt_age` (an ask's open age) and work_passes.rs `format_age_hm_no_days`.
pub fn age_m_hm(seconds: f64) -> String {
    let s = seconds.max(0.0) as i64;
    if s < 3600 {
        format!("{}m", s / 60)
    } else {
        format!("{}h{:02}m", s / 3600, s % 3600 / 60)
    }
}

/// [`age_m_hm`] below a day, then days and zero-padded hours, `1d03h`. Folded onto it 12-08: fleetd-bones work_passes.rs
/// `format_age_hm` and fleetd-planner burn/mod.rs `fmt_in`.
pub fn age_m_dh(seconds: f64) -> String {
    let s = seconds.max(0.0) as i64;
    if s < 86_400 {
        age_m_hm(seconds)
    } else {
        format!("{}d{:02}h", s / 86_400, s % 86_400 / 3600)
    }
}

/// `45m`, or `5h20m` from two hours (gen3 `pk.span`, fleetd/pk.py). Folded onto it 12-08: fleetd-bones seat_passes/mod.rs
/// `pk_span` (which read `+inf` as `0m`), fleetd-gates watch/red.rs `span`, fleetd-planner usageread.rs `pk_span` and
/// fleetd-seats health.rs `span`.
pub fn pk_span(seconds: f64) -> String {
    let s = seconds.max(0.0) as i64;
    if s < 7200 {
        format!("{}m", s / 60)
    } else {
        format!("{}h{:02}m", s / 3600, s % 3600 / 60)
    }
}

/// `95s`, `4m`, `3h12m`: whole seconds under two minutes, whole minutes under two hours, else hours and zero-padded
/// minutes (gen3 `state._age`). Folded onto it 12-08: fleetd-seats gather.rs `age` and fleetd-planner pools.rs `span`.
pub fn state_age(seconds: f64) -> String {
    let s = seconds.max(0.0) as i64;
    if s < 120 {
        format!("{s}s")
    } else if s < 7200 {
        format!("{}m", s / 60)
    } else {
        format!("{}h{:02}m", s / 3600, s % 3600 / 60)
    }
}

/// Hours as `5.0h`, or `2d03h` from 48 hours (gen3 `pk.span_hours`). Folded onto it 12-08: fleetd-planner modes.rs `hours`
/// and burn/read.rs `fmt_span_hours`, and fleetd-console pages_ops_supply.rs `span_hours` (an unread figure is their `?`).
pub fn span_hours(hours: f64) -> String {
    if !hours.is_finite() {
        return "0.0h".to_owned();
    }
    if hours < 48.0 {
        format!("{hours:.1}h")
    } else {
        let h = hours.floor() as i64;
        format!("{}d{:02}h", h / 24, h % 24)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bytes every folded copy's callers printed (stated.rs's `age_matches_gen3s_units` still pins its own). The `age_hm`,
    /// `age_dh`, `pk_span` and `state_age` columns are gen3 `capacity._age`, `poolfold._age`, `pk.span` and `state._age` run
    /// in python3, but for NaN, where gen3's `int()` raises and every Rust copy read 0.
    #[test]
    fn age_words_read_as_gen3s() {
        type Row = (f64, &'static str, &'static str, &'static str, &'static str, &'static str, &'static str, &'static str);
        let rows: &[Row] = &[
            // seconds, ago_words, age_hm, age_dh, age_m_hm, age_m_dh, pk_span, state_age
            (-5.0, "0s", "0s", "0s", "0m", "0m", "0m", "0s"),
            (f64::NAN, "0s", "0s", "0s", "0m", "0m", "0m", "0s"),
            (0.0, "0s", "0s", "0s", "0m", "0m", "0m", "0s"),
            (45.9, "45s", "45s", "45s", "0m", "0m", "0m", "45s"),
            (59.0, "59s", "59s", "59s", "0m", "0m", "0m", "59s"),
            (60.0, "1m", "1m", "1m", "1m", "1m", "1m", "60s"),
            (119.0, "1m", "1m", "1m", "1m", "1m", "1m", "119s"),
            (120.0, "2m", "2m", "2m", "2m", "2m", "2m", "2m"),
            (3599.0, "59m", "59m", "59m", "59m", "59m", "59m", "59m"),
            (3600.0, "1h", "1h00m", "1h00m", "1h00m", "1h00m", "60m", "60m"),
            (5400.0, "1h", "1h30m", "1h30m", "1h30m", "1h30m", "90m", "90m"),
            (7199.0, "1h", "1h59m", "1h59m", "1h59m", "1h59m", "119m", "119m"),
            (7260.0, "2h", "2h01m", "2h01m", "2h01m", "2h01m", "2h01m", "2h01m"),
            (86_399.0, "23h", "23h59m", "23h59m", "23h59m", "23h59m", "23h59m", "23h59m"),
            (86_400.0, "1d", "24h00m", "24h00m", "24h00m", "1d00h", "24h00m", "24h00m"),
            (169_200.0, "1d", "47h00m", "47h00m", "47h00m", "1d23h", "47h00m", "47h00m"),
            (172_800.0, "2d", "48h00m", "2d00h", "48h00m", "2d00h", "48h00m", "48h00m"),
            (200_000.0, "2d", "55h33m", "2d07h", "55h33m", "2d07h", "55h33m", "55h33m"),
            (1_411_200.0, "16d", "392h00m", "16d08h", "392h00m", "16d08h", "392h00m", "392h00m"),
        ];
        for &(s, ago, hm, dh, m_hm, m_dh, pk, state) in rows {
            assert_eq!(ago_words(s), ago, "ago_words({s})");
            assert_eq!(age_hm(s), hm, "age_hm({s})");
            assert_eq!(age_dh(s), dh, "age_dh({s})");
            assert_eq!(age_m_hm(s), m_hm, "age_m_hm({s})");
            assert_eq!(age_m_dh(s), m_dh, "age_m_dh({s})");
            assert_eq!(pk_span(s), pk, "pk_span({s})");
            assert_eq!(state_age(s), state, "state_age({s})");
        }
        // Integer ages, the console's: the same words.
        assert_eq!((ago_words(-3i64), ago_words(59u64), ago_words(7200i128), ago_words(90_000u32)), ("0s".into(), "59s".into(), "2h".into(), "1d".into()));
    }

    #[test]
    fn span_hours_reads_tenths_then_days() {
        for (h, want) in [(0.0, "0.0h"), (5.0, "5.0h"), (47.96, "48.0h"), (48.0, "2d00h"), (50.5, "2d02h"), (75.9, "3d03h"), (-1.0, "-1.0h")] {
            assert_eq!(span_hours(h), want, "{h}");
        }
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;

    #[test]
    fn span_hours_reads_nan_and_infinities_as_zero() {
        assert_eq!(span_hours(f64::NAN), "0.0h");
        assert_eq!(span_hours(f64::INFINITY), "0.0h");
        assert_eq!(span_hours(f64::NEG_INFINITY), "0.0h");
        assert_eq!(span_hours(-1.0), "-1.0h");
    }
}
