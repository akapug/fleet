//! Short age and span words: how long ago, or how long until, in the fewest characters that still read at a glance.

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

pub fn ago_words<T: WholeSeconds>(seconds: T) -> String {
    let s = seconds.whole_seconds().max(0);
    for (size, unit) in [(86_400, "d"), (3600, "h"), (60, "m")] {
        if s >= size {
            return format!("{}{unit}", s / size);
        }
    }
    format!("{s}s")
}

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

pub fn age_dh(seconds: f64) -> String {
    let s = seconds.max(0.0) as i64;
    if s < 48 * 3600 {
        age_hm(seconds)
    } else {
        format!("{}d{:02}h", s / 86_400, s % 86_400 / 3600)
    }
}

/// `0m`, `12m`, `3h05m`: [`age_hm`] without a seconds word (under a minute reads `0m`).
pub fn age_m_hm(seconds: f64) -> String {
    let s = seconds.max(0.0) as i64;
    if s < 3600 {
        format!("{}m", s / 60)
    } else {
        format!("{}h{:02}m", s / 3600, s % 3600 / 60)
    }
}

/// [`age_m_hm`] below a day, then days and zero-padded hours, `1d03h`.
pub fn age_m_dh(seconds: f64) -> String {
    let s = seconds.max(0.0) as i64;
    if s < 86_400 {
        age_m_hm(seconds)
    } else {
        format!("{}d{:02}h", s / 86_400, s % 86_400 / 3600)
    }
}

pub fn pk_span(seconds: f64) -> String {
    let s = seconds.max(0.0) as i64;
    if s < 7200 {
        format!("{}m", s / 60)
    } else {
        format!("{}h{:02}m", s / 3600, s % 3600 / 60)
    }
}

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
